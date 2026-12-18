
use crate::doctor::{Check, FAULT, OK};
use fleetd_infra::ledger_resume::{self, checkpoint_path};
use fleetd_seats::health::{ApiSettings, ApiState, LedgerInput, MainBinding, Reading};
use fleetd_seats::health_read::{fold_line, recorded_failure, seat_api_reading, CHECKPOINT, LEDGER};
use serde_json::{Map, Value};
use std::io::ErrorKind;
use std::path::Path;

const WINDOW_S: f64 = 1800.0;

fn read_api_ledger(global_dir: &Path, now: f64) -> (ApiState, Option<String>) {
    let path = global_dir.join(LEDGER);
    let ckpt = checkpoint_path(&path, CHECKPOINT);
    let floor = now - WINDOW_S;
    let mut slot = ledger_resume::load::<ApiState>(&ckpt).map(|(c, mut s)| {
        s.window_s = WINDOW_S;
        (c, s)
    });
    match ledger_resume::fold_resumed(
        &path,
        &mut slot,
        Some(floor),
        || ApiState::new(WINDOW_S),
        |s, _, line| fold_line(s, line),
    ) {
        Ok(_) => {
            let mut state = slot.map_or_else(|| ApiState::new(WINDOW_S), |(_, s)| s);
            state.prune(floor);
            (state, None)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (ApiState::new(WINDOW_S), None),
        Err(e) => (
            ApiState::new(WINDOW_S),
            Some(format!("the proxy-usage ledger {} did not read: {e}", path.display())),
        ),
    }
}

/// Evaluate the live `api` health check for a registered seat record using `seat_api_reading`.
pub fn seat_api_check(global_dir: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Check {
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
    let main = session.map_or(MainBinding::Unnamed, |s| MainBinding::Named(s.to_owned()));
    let provider_from_record = record
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let ended = session.and_then(|s| recorded_failure(global_dir, s, now));
    let (state, why) = read_api_ledger(global_dir, now);
    let settings = ApiSettings::default();
    let reading = seat_api_reading(
        global_dir,
        seat,
        now,
        LedgerInput {
            state: &state,
            why,
            main,
            settings: &settings,
            provider_from_record,
            posted_epoch: None,
        },
        ended.as_ref(),
        None,
        None,
        None,
    );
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
    fn proxy_ledger_error_streak_fires_fault_without_writing_checkpoint() {
        let s = Scratch::new("streak");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";
        let ledger = s.root.join(LEDGER);
        let lines = [
            fail_row(now - 60.0, seat, "sess-main", 500, "api_error"),
            fail_row(now - 40.0, seat, "sess-main", 500, "api_error"),
            fail_row(now - 20.0, seat, "sess-main", 500, "api_error"),
        ]
        .join("\n")
            + "\n";
        fs::write(&ledger, lines).expect("write ledger");

        let check = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(check.verdict, FAULT, "3 consecutive 500s must fire FAULT: {check:?}");
        assert!(
            check.detail.contains("3 consecutive failed request(s)"),
            "expected failure count in detail: {check:?}"
        );
        assert!(
            !checkpoint_path(&ledger, CHECKPOINT).exists(),
            "read-only seat_api_check must not write a checkpoint file"
        );
    }

    #[test]
    fn subagent_session_failures_do_not_fault_bound_main_seat() {
        let s = Scratch::new("subagent");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";
        let lines = [
            fail_row(now - 60.0, seat, "sess-subagent", 500, "api_error"),
            fail_row(now - 40.0, seat, "sess-subagent", 500, "api_error"),
            fail_row(now - 20.0, seat, "sess-subagent", 500, "api_error"),
        ]
        .join("\n")
            + "\n";
        fs::write(s.root.join(LEDGER), lines).expect("write ledger");

        let check = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(check.verdict, OK, "subagent failures must not fault main session: {check:?}");
    }

    #[test]
    fn unbound_seat_with_ledger_rows_reports_unknown_not_ok() {
        let s = Scratch::new("unbound");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";
        let line = fail_row(now - 20.0, seat, "sess-any", 500, "api_error") + "\n";
        fs::write(s.root.join(LEDGER), line).expect("write ledger");

        let check = seat_api_check(&s.root, seat, &seat_record(None), now);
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

        let dir_check = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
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
            let sym_check = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
            assert_eq!(sym_check.verdict, UNKNOWN, "symlink ledger must fail closed as UNKNOWN: {sym_check:?}");
            assert!(
                sym_check.detail.contains("did not read"),
                "expected symlink refusal detail: {sym_check:?}"
            );
        }
    }

    #[test]
    fn absent_ledger_is_ok_and_413_streak_recommends_fold() {
        let s = Scratch::new("remedy");
        let now = 1_796_900_000.0;
        let seat = "neon-worker";

        let absent = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(absent.verdict, OK, "absent ledger with no failed turn is OK: {absent:?}");

        let lines = [
            fail_row(now - 60.0, seat, "sess-main", 413, "request_too_large"),
            fail_row(now - 40.0, seat, "sess-main", 413, "request_too_large"),
            fail_row(now - 20.0, seat, "sess-main", 413, "request_too_large"),
        ]
        .join("\n")
            + "\n";
        fs::write(s.root.join(LEDGER), lines).expect("write 413 ledger");

        let fold = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(fold.verdict, FAULT, "413 streak must fire FAULT: {fold:?}");
        assert!(
            fold.remedy.contains("fleet seat fold neon-worker"),
            "expected fold remedy: {fold:?}"
        );
    }

    #[test]
    fn seat_api_check_reads_daily_rotated_proxy_usage_files() {
        let s = Scratch::new("daily");
        let t = |iso: &str| fleetd_infra::time::UtcTimestamp::parse_rfc3339(iso).unwrap().as_unix_f64();
        let now = t("2026-12-16T00:05:00Z");
        let seat = "neon-worker";

        fs::write(
            s.root.join("proxy-usage-2026-12-15.jsonl"),
            format!("{}\n", fail_row(t("2026-12-15T23:59:00Z"), seat, "sess-main", 413, "request_too_large")),
        )
        .expect("write day 15");
        fs::write(
            s.root.join("proxy-usage-2026-12-16.jsonl"),
            format!(
                "{}\n{}\n",
                fail_row(t("2026-12-16T00:01:00Z"), seat, "sess-main", 413, "request_too_large"),
                fail_row(t("2026-12-16T00:03:00Z"), seat, "sess-main", 413, "request_too_large"),
            ),
        )
        .expect("write day 16");

        let got = seat_api_check(&s.root, seat, &seat_record(Some("sess-main")), now);
        assert_eq!(got.verdict, FAULT, "3-row 413 streak across UTC midnight day files must fire FAULT: {got:?}");
    }
}
