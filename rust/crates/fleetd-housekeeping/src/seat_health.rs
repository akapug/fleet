
use crate::doctor::{Check, FAULT, NA, OK};
use fleetd_seats::health::Reading;
use fleetd_seats::health_read::standing_api_reading;
use serde_json::{Map, Value};
use std::path::Path;

/// Evaluate the live `api` health check for a registered seat record.
pub fn seat_api_check(global_dir: &Path, state_root: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Check {
    let (reading, held) = match standing_api_reading(global_dir, state_root, seat, record, now) {
        Ok(got) => got,
        Err(why) => return Check::unknown("api", format!("seat-health's settings did not read: {why}")),
    };
    if let (Reading::Unwell(_), Some(why)) = (&reading.reading, &held) {
        return Check::say("api", NA, format!("held on purpose: {why}; {}", reading.text));
    }
    match reading.reading {
        Reading::Unwell(_) => {
            let remedy = match reading.remedy.as_deref() {
                Some("fold") => format!("fold the seat (`fleet seat fold {seat}`)"),
                Some("wait") => "wait for the upstream/proxy hold to clear or inspect proxy status".to_owned(),
                _ => "inspect the seat's failed turn or archive it if set aside".to_owned(),
            };
            Check::new("api", FAULT, reading.text, remedy, None)
        }
        Reading::Unknown(reason) => {
            let detail = if reading.text.is_empty() { reason } else { reading.text };
            Check::unknown("api", detail)
        }
        Reading::Healthy => Check::say("api", OK, reading.text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::UNKNOWN;
    use fleetd_seats::health_read::LEDGER;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    struct Scratch {
        root: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "g5-d13-seat-health-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("create scratch dir");
            Self { root }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn seat_record(session: Option<&str>) -> Map<String, Value> {
        let mut rec = Map::new();
        if let Some(s) = session {
            rec.insert("session".into(), json!(s));
        }
        rec
    }

    fn fail_row(ts: f64, seat: &str, session: &str, status: i64, err_type: &str) -> String {
        json!({
            "v": 1,
            "kind": "request",
            "ts": ts,
            "seat": seat,
            "session_id": session,
            "failed": true,
            "fail": {
                "status_code": status,
                "body": json!({"error": {"type": err_type}}).to_string()
            }
        })
        .to_string()
    }

    #[test]
    fn unbound_seat_with_ledger_rows_reports_unknown_not_ok() {
        let s = Scratch::new("unbound");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";
        let line = fail_row(now - 20.0, seat, "sess-any", 500, "api_error") + "\n";
        fs::write(s.root.join(LEDGER), line).expect("write ledger");

        let check = seat_api_check(&s.root, &s.root, seat, &seat_record(None), now);
        assert_eq!(check.verdict, UNKNOWN, "unnamed main session with ledger rows must be UNKNOWN: {check:?}");
        assert!(
            check.detail.contains("main session is not bound"),
            "expected unbound-session explanation: {check:?}"
        );
    }

    #[test]
    fn unreadable_or_symlink_ledger_reports_unknown_not_ok() {
        let s = Scratch::new("unreadable");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";
        let ledger = s.root.join(LEDGER);
        fs::create_dir_all(&ledger).expect("dir where ledger file belongs");

        let dir_check = seat_api_check(&s.root, &s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(dir_check.verdict, UNKNOWN, "directory ledger must fail closed as UNKNOWN: {dir_check:?}");
        assert!(
            dir_check.detail.contains("did not read"),
            "expected unreadable ledger detail: {dir_check:?}"
        );

        #[cfg(unix)]
        {
            fs::remove_dir(&ledger).expect("remove dir");
            let real = s.root.join("elsewhere.jsonl");
            fs::write(&real, "").expect("write target");
            std::os::unix::fs::symlink(&real, &ledger).expect("symlink ledger");
            let sym_check = seat_api_check(&s.root, &s.root, seat, &seat_record(Some("sess-main")), now);
            assert_eq!(sym_check.verdict, UNKNOWN, "symlink ledger must fail closed as UNKNOWN: {sym_check:?}");
            assert!(
                sym_check.detail.contains("did not read"),
                "expected symlink refusal detail: {sym_check:?}"
            );
        }
    }
}
