//! Canonical obligation view for `fleet digest` (`recovery_view` and `obligation_rows`).

use fleetd_bones::kernel::{secs, Held, State};
use serde_json::{json, Value};
use std::sync::Arc;

pub type RecoveryReader = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

fn state_word(state: State) -> &'static str {
    match state {
        State::Open => "Open",
        State::Breached => "Breached",
        State::Discharged => "Discharged",
    }
}

pub fn obligation_rows(held: &[(String, Held)]) -> Vec<Value> {
    let mut rows: Vec<(bool, f64, String, Value)> = held
        .iter()
        .map(|(id, h)| {
            let state = state_word(h.state);
            let cleared = match h.state {
                State::Open | State::Breached => Value::Null,
                State::Discharged => Value::String(h.result.clone().unwrap_or_else(|| state.to_owned())),
            };
            let owner = if h.owner.trim().is_empty() {
                "unowned"
            } else {
                h.owner.as_str()
            };
            let kind = if id.starts_with("fix-red/") {
                "red-fixer"
            } else {
                "overdue"
            };
            let deadline = secs(h.deadline);
            let row = json!({
                "id": id,
                "owner": owner,
                "kind": kind,
                "why": h.why,
                "deadline": deadline,
                "state": state,
                "result": h.result,
                "cleared": cleared,
            });
            let is_cleared = !row["cleared"].is_null();
            (is_cleared, deadline, id.clone(), row)
        })
        .collect();
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    rows.into_iter().map(|(_, _, _, row)| row).collect()
}

pub fn recovery_view(reader: Option<&RecoveryReader>) -> Value {
    let Some(reader) = reader else {
        return json!({"state": "UNKNOWN", "why": "no recovery oversight is mounted", "obligations": null});
    };
    match reader() {
        Ok(obligations) => json!({"state": "OK", "why": null, "obligations": obligations}),
        Err(why) => json!({
            "state": "UNKNOWN",
            "why": format!("recovery oversight read failed: {why}"),
            "obligations": null,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::Digest;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn recovery_view_and_digest_handle_bound_unmounted_and_failing_readers() {
        let root = std::env::temp_dir().join(format!("g5-recovery-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let unmounted = recovery_view(None);
        assert_eq!(unmounted["state"], json!("UNKNOWN"));
        assert!(unmounted["obligations"].is_null());

        let failing: RecoveryReader = Arc::new(|| Err("store unreadable".into()));
        let failed = recovery_view(Some(&failing));
        assert_eq!(failed["state"], json!("UNKNOWN"));
        assert!(failed["why"].as_str().unwrap_or("").contains("store unreadable"));

        let held = vec![
            (
                "retro-complete/a".into(),
                Held {
                    owner: "".into(),
                    deadline: UNIX_EPOCH + Duration::from_secs(100),
                    opened_at: UNIX_EPOCH + Duration::from_secs(50),
                    remedy: "retro-complete-digest".into(),
                    why: "update artifact".into(),
                    state: State::Breached,
                    result: None,
                    closed_at: None,
                },
            ),
            (
                "fix-red/b".into(),
                Held {
                    owner: "seat-a".into(),
                    deadline: UNIX_EPOCH + Duration::from_secs(200),
                    opened_at: UNIX_EPOCH + Duration::from_secs(150),
                    remedy: "keeper".into(),
                    why: "fix red".into(),
                    state: State::Discharged,
                    result: Some("green".into()),
                    closed_at: None,
                },
            ),
        ];
        let rows = obligation_rows(&held);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], json!("retro-complete/a"));
        assert_eq!(rows[0]["owner"], json!("unowned"));
        assert_eq!(rows[0]["kind"], json!("overdue"));
        assert_eq!(rows[1]["id"], json!("fix-red/b"));
        assert_eq!(rows[1]["kind"], json!("red-fixer"));
        assert_eq!(rows[1]["cleared"], json!("green"));

        let reader: RecoveryReader = Arc::new(move || Ok(rows.clone()));
        let ans = Digest::new(&root, &root).with_recovery(reader).serve("seat-a", &["--json".into()]);
        assert_eq!(ans.rc, 0, "{ans:?}");
        let doc: Value = serde_json::from_str(&ans.lines[0]).unwrap();
        assert_eq!(doc["recovery"]["state"], json!("OK"));
        assert_eq!(doc["obligations"].as_array().map(Vec::len), Some(2));

        let _ = std::fs::remove_dir_all(&root);
    }
}
