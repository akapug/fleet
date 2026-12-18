//! Written once the carried SessionStart(compact) answer has reached the seat ([`settle_incident`], from
//! `crate::settle::answered`). Idempotent per `(session_id, compact_epoch, carry_attempt)` under an exclusive ledger
//! lock, and fail-closed on missing/unreadable/symlinked manifests, unread or mismatched custody/window fields, or an
//! unreadable/symlinked `incidents.jsonl`. Performs no live page or recovery.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

use fleetd_infra::fs::{open_no_follow, read_regular, LockGuard};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};

use super::owners::py_str;
use super::{manifest_path, store_dir};
use crate::effects::ValidatedEffect;

/// The effect a confirmed carried fold's answer stages for its one compaction incident row ([`settle_incident`]).
pub const INCIDENT: &str = "powercompact_incident";

const INCIDENTS_FILE: &str = "incidents.jsonl";
const INCIDENT_LOCK_FILE: &str = "incidents.jsonl.lock";
const INCIDENT_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Custody and window expected for a confirmed harness compaction incident.
pub(crate) struct ExpectedCustody<'a> {
    pub session: &'a str,
    pub epoch: &'a str,
    pub attempt: &'a str,
    pub witness_sha: &'a str,
    pub seat: &'a str,
}

/// Diagnostic reason why no confirmed compaction incident row was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CustodyDiagnostic {
    UnreadSession,
    UnreadSeat,
    UnknownWindow,
    UnreadWitness,
    MissingManifest,
    UnreadableManifest,
    SessionMismatch,
    SeatMismatch,
    WindowMismatch,
    WitnessMismatch,
    LedgerUnreadable,
    WriteFailed,
}

/// Outcome of attempting to record one confirmed harness compaction incident.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IncidentOutcome {
    Recorded(Value),
    Duplicate(Value),
    Skipped(CustodyDiagnostic),
}

fn non_blank(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then_some(s)
}

fn manifest_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if v.is_null() || v.is_boolean() || v.is_array() || v.is_object() {
        return None;
    }
    let s = py_str(Some(v), "");
    (!s.trim().is_empty()).then_some(s)
}

/// Stage the `powercompact_incident` effect when every custody and window field is read and non-blank.
pub(super) fn effect(expected: &ExpectedCustody<'_>) -> Option<ValidatedEffect> {
    non_blank(expected.session)?;
    non_blank(expected.seat)?;
    non_blank(expected.epoch)?;
    non_blank(expected.attempt)?;
    non_blank(expected.witness_sha)?;
    ValidatedEffect::from_value(&json!({
        "op": INCIDENT,
        "args": {
            "session": expected.session,
            "epoch": expected.epoch,
            "attempt": expected.attempt,
            "witness_sha": expected.witness_sha,
            "seat": expected.seat,
        },
    }))
    .ok()
}

/// Record at most one confirmed compaction incident row in `<global_dir>/.state/powercompact/incidents.jsonl`.
///
/// Fails closed with a [`CustodyDiagnostic`] whenever caller or manifest custody/window is unread, unknown,
/// unreadable, symlinked, or mismatched, or when the existing incident ledger cannot be locked/read.
pub(crate) fn record_compaction_incident(global_dir: &Path, expected: &ExpectedCustody<'_>) -> IncidentOutcome {
    if non_blank(expected.session).is_none() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSession);
    }
    if non_blank(expected.seat).is_none() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSeat);
    }
    if non_blank(expected.epoch).is_none() || non_blank(expected.attempt).is_none() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnknownWindow);
    }
    if non_blank(expected.witness_sha).is_none() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadWitness);
    }

    let mpath = manifest_path(global_dir, expected.session);
    let manifest_bytes = match read_regular(&mpath) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return IncidentOutcome::Skipped(CustodyDiagnostic::MissingManifest);
        }
        Err(_) => {
            return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadableManifest);
        }
    };
    let manifest = match fleetd_infra::json::decode::<Value>(&manifest_bytes) {
        Ok(Value::Object(map)) => map,
        _ => return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadableManifest),
    };

    let Some(m_session) = manifest.get("session_id").and_then(Value::as_str).and_then(non_blank) else {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSession);
    };
    if m_session != expected.session {
        return IncidentOutcome::Skipped(CustodyDiagnostic::SessionMismatch);
    }
    let Some(m_seat) = manifest.get("seat").and_then(Value::as_str).and_then(non_blank) else {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSeat);
    };
    if m_seat != expected.seat {
        return IncidentOutcome::Skipped(CustodyDiagnostic::SeatMismatch);
    }
    let (Some(m_epoch), Some(m_attempt)) = (
        manifest_text(manifest.get("compact_epoch")),
        manifest_text(manifest.get("carry_attempt")),
    ) else {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnknownWindow);
    };
    if m_epoch != expected.epoch || m_attempt != expected.attempt {
        return IncidentOutcome::Skipped(CustodyDiagnostic::WindowMismatch);
    }
    let Some(m_witness) = manifest.get("witness_sha").and_then(Value::as_str).and_then(non_blank) else {
        return IncidentOutcome::Skipped(CustodyDiagnostic::UnreadWitness);
    };
    if m_witness != expected.witness_sha {
        return IncidentOutcome::Skipped(CustodyDiagnostic::WitnessMismatch);
    }

    let sdir = store_dir(global_dir);
    if fs::create_dir_all(&sdir).is_err() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::LedgerUnreadable);
    }
    let lock_path = sdir.join(INCIDENT_LOCK_FILE);
    let _guard = match LockGuard::exclusive_until(
        &lock_path,
        Instant::now() + INCIDENT_LOCK_WAIT,
        Duration::from_millis(5),
    ) {
        Ok(guard) => guard,
        Err(_) => return IncidentOutcome::Skipped(CustodyDiagnostic::LedgerUnreadable),
    };

    let ipath = sdir.join(INCIDENTS_FILE);
    let existing = match read_regular(&ipath) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(_) => return IncidentOutcome::Skipped(CustodyDiagnostic::LedgerUnreadable),
    };
    let existing_text = String::from_utf8_lossy(&existing);
    for line in existing_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row @ Value::Object(_)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
            continue;
        };
        if row.get("kind").and_then(Value::as_str) == Some("compaction")
            && row.get("session_id").and_then(Value::as_str) == Some(expected.session)
            && manifest_text(row.get("compact_epoch")).as_deref() == Some(expected.epoch)
            && manifest_text(row.get("carry_attempt")).as_deref() == Some(expected.attempt)
        {
            return IncidentOutcome::Duplicate(row);
        }
    }

    let recorded_at = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let row = json!({
        "kind": "compaction",
        "session_id": expected.session,
        "compact_epoch": expected.epoch,
        "carry_attempt": expected.attempt,
        "seat": expected.seat,
        "witness_sha": expected.witness_sha,
        "recorded_at": recorded_at,
    });
    let Ok(encoded) = fleetd_infra::json::encode_compact_sorted(&row) else {
        return IncidentOutcome::Skipped(CustodyDiagnostic::WriteFailed);
    };
    let mut fh = match open_no_follow(&ipath, fs::OpenOptions::new().append(true).create(true), false) {
        Ok(fh) => fh,
        Err(_) => return IncidentOutcome::Skipped(CustodyDiagnostic::WriteFailed),
    };
    if fh.write_all(format!("{encoded}\n").as_bytes()).is_err() {
        return IncidentOutcome::Skipped(CustodyDiagnostic::WriteFailed);
    }
    IncidentOutcome::Recorded(row)
}

/// Settle a delivered `powercompact_incident` effect by writing at most one confirmed compaction incident row.
pub fn settle_incident(global_dir: &Path, effect: &ValidatedEffect) {
    let field = |k: &str| effect.args.get(k).and_then(Value::as_str).unwrap_or("");
    let expected = ExpectedCustody {
        session: field("session"),
        epoch: field("epoch"),
        attempt: field("attempt"),
        witness_sha: field("witness_sha"),
        seat: field("seat"),
    };
    let _ = record_compaction_incident(global_dir, &expected);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-pc-incident-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_manifest(global: &Path, session: &str, doc: Value) {
        let sdir = store_dir(global);
        fs::create_dir_all(&sdir).unwrap();
        fs::write(manifest_path(global, session), serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    fn valid_manifest() -> Value {
        json!({
            "v": 1,
            "session_id": "sess-1",
            "seat": "heron",
            "compact_epoch": "1797500000.5",
            "carry_attempt": "att-1",
            "witness_sha": "sha-1",
        })
    }

    fn valid_expected() -> ExpectedCustody<'static> {
        ExpectedCustody {
            session: "sess-1",
            epoch: "1797500000.5",
            attempt: "att-1",
            witness_sha: "sha-1",
            seat: "heron",
        }
    }

    #[test]
    fn confirmed_incident_is_recorded_once_and_deduplicated_by_generation() {
        let dir = fresh_dir("idempotent");
        write_manifest(&dir, "sess-1", valid_manifest());

        let first = record_compaction_incident(&dir, &valid_expected());
        let first_row = match first {
            IncidentOutcome::Recorded(row) => row,
            other => panic!("expected Recorded, got {other:?}"),
        };
        assert_eq!(first_row["kind"], json!("compaction"));
        assert_eq!(first_row["session_id"], json!("sess-1"));
        assert_eq!(first_row["seat"], json!("heron"));
        assert_eq!(first_row["compact_epoch"], json!("1797500000.5"));
        assert_eq!(first_row["carry_attempt"], json!("att-1"));
        assert_eq!(first_row["witness_sha"], json!("sha-1"));

        let second = record_compaction_incident(&dir, &valid_expected());
        assert_eq!(second, IncidentOutcome::Duplicate(first_row));

        let lines: Vec<String> = fs::read_to_string(store_dir(&dir).join(INCIDENTS_FILE))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custody_diagnostics_cover_unread_unknown_missing_unreadable_and_mismatched_cases() {
        let dir = fresh_dir("diagnostics");
        write_manifest(&dir, "sess-1", valid_manifest());

        // Caller-side unread/unknown custody or window.
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: " ", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSession)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { seat: "", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSeat)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { epoch: "", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnknownWindow)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { attempt: "", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnknownWindow)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { witness_sha: "", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadWitness)
        );

        // Missing manifest.
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-missing", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::MissingManifest)
        );

        // Mismatched custody/window against manifest.
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { seat: "sparrow", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::SeatMismatch)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { epoch: "1797500099.0", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::WindowMismatch)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { attempt: "att-2", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::WindowMismatch)
        );
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { witness_sha: "sha-other", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::WitnessMismatch)
        );

        // Manifest-side unread/mismatched fields.
        write_manifest(&dir, "sess-bad-sid", json!({"session_id": "sess-other", "seat": "heron", "compact_epoch": "e", "carry_attempt": "a", "witness_sha": "w"}));
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-bad-sid", epoch: "e", attempt: "a", witness_sha: "w", seat: "heron" }),
            IncidentOutcome::Skipped(CustodyDiagnostic::SessionMismatch)
        );
        write_manifest(&dir, "sess-empty-seat", json!({"session_id": "sess-empty-seat", "seat": "", "compact_epoch": "e", "carry_attempt": "a", "witness_sha": "w"}));
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-empty-seat", epoch: "e", attempt: "a", witness_sha: "w", seat: "heron" }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadSeat)
        );
        write_manifest(&dir, "sess-no-window", json!({"session_id": "sess-no-window", "seat": "heron", "compact_epoch": null, "carry_attempt": "a", "witness_sha": "w"}));
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-no-window", epoch: "e", attempt: "a", witness_sha: "w", seat: "heron" }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnknownWindow)
        );

        // Unreadable / non-JSON / symlinked manifest.
        fs::write(manifest_path(&dir, "sess-corrupt"), b"not json").unwrap();
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-corrupt", ..valid_expected() }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadableManifest)
        );
        let outside = dir.join("outside.manifest.json");
        fs::write(&outside, serde_json::to_vec(&json!({"session_id": "sess-sym", "seat": "heron", "compact_epoch": "e", "carry_attempt": "a", "witness_sha": "w"})).unwrap()).unwrap();
        symlink(&outside, manifest_path(&dir, "sess-sym")).unwrap();
        assert_eq!(
            record_compaction_incident(&dir, &ExpectedCustody { session: "sess-sym", epoch: "e", attempt: "a", witness_sha: "w", seat: "heron" }),
            IncidentOutcome::Skipped(CustodyDiagnostic::UnreadableManifest)
        );

        assert!(!store_dir(&dir).join(INCIDENTS_FILE).exists(), "no incident row may be written on any skipped diagnostic");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_or_symlinked_ledger_fails_closed() {
        let dir = fresh_dir("ledger-fail-closed");
        write_manifest(&dir, "sess-1", valid_manifest());

        // Symlinked incidents.jsonl -> LedgerUnreadable, target untouched.
        let decoy = dir.join("decoy.jsonl");
        fs::write(&decoy, b"").unwrap();
        let ipath = store_dir(&dir).join(INCIDENTS_FILE);
        symlink(&decoy, &ipath).unwrap();
        assert_eq!(
            record_compaction_incident(&dir, &valid_expected()),
            IncidentOutcome::Skipped(CustodyDiagnostic::LedgerUnreadable)
        );
        assert!(fs::read(&decoy).unwrap().is_empty());
        fs::remove_file(&ipath).unwrap();

        // Unreadable existing incidents.jsonl (mode 0000) -> LedgerUnreadable (only when non-root).
        fs::write(&ipath, b"").unwrap();
        fs::set_permissions(&ipath, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&ipath).is_err() {
            assert_eq!(
                record_compaction_incident(&dir, &valid_expected()),
                IncidentOutcome::Skipped(CustodyDiagnostic::LedgerUnreadable)
            );
        }
        fs::set_permissions(&ipath, fs::Permissions::from_mode(0o600)).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn effect_builder_rejects_unread_custody_and_unknown_window() {
        assert!(effect(&ExpectedCustody { seat: "", ..valid_expected() }).is_none());
        assert!(effect(&ExpectedCustody { epoch: "", ..valid_expected() }).is_none());
        assert!(effect(&ExpectedCustody { attempt: "", ..valid_expected() }).is_none());
        assert!(effect(&ExpectedCustody { witness_sha: "", ..valid_expected() }).is_none());
        assert!(effect(&ExpectedCustody { session: "", ..valid_expected() }).is_none());
        let eff = effect(&valid_expected()).expect("valid custody builds effect");
        assert_eq!(eff.op, INCIDENT);
    }
}
