//! The front links both duties, so it is the one place that joins them.

use crate::auth::Identities;
use crate::keys::ADMIN_KEY_FILE;
use fleetd_gates::land::ports::{Filing, TaskDoor};
use fleetd_infra::duty::{Call, Duty};
use fleetd_tasks::Tasks;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const ADMIN_KEY_MAX_BYTES: u64 = 64 * 1024;
const MAX_DEADLINE_FALLBACK: Duration = Duration::from_secs(86_400);

/// The words of `task report` for a filing, as a producer says them.
pub(crate) fn report_args(f: &Filing) -> Vec<String> {
    let mut args: Vec<String> = [
        "--producer", "--cause", &f.cause, "--event-id", &f.event_id, "--note", &f.note, "--priority", &f.priority,
        "--project", &f.project, "--act", &f.act, "--due", &f.due,
    ]
    .iter()
    .map(|w| (*w).to_owned())
    .collect();
    if !f.owner.is_empty() {
        args.extend(["--owner".to_owned(), f.owner.clone()]);
    }
    args.extend(["--".to_owned(), f.title.clone()]);
    args
}

/// What a task verb printed, out of the native port's reply; its last line where it was refused.
pub(crate) fn said(reply: &Value) -> Result<String, String> {
    let exit = reply.get("exit").and_then(Value::as_i64).ok_or("native task port returned an invalid response")?;
    let text = |k: &str| reply.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    if exit != 0 {
        let said = if text("stderr").trim().is_empty() { text("stdout") } else { text("stderr") };
        return Err(said.trim().lines().last().unwrap_or("native task refused").chars().take(300).collect());
    }
    Ok(text("stdout"))
}

/// The row a report named.
pub(crate) fn row_in(out: &str) -> Result<String, String> {
    out.split(|c: char| c.is_whitespace() || c == ':')
        .find(|w| w.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        .map(str::to_owned)
        .ok_or_else(|| format!("the report door named no row: {}", out.trim().chars().take(200).collect::<String>()))
}

struct LandTasks {
    global: PathBuf,
    state_root: PathBuf,
    tasks: Arc<Tasks>,
    /// The front's identities, opened at the first call: the identity store the front holds (crate::auth).
    identities: OnceLock<Identities>,
}

/// The door over duty 8 (`tasks`, whose record is under `global`), calling as the administrator key under `state_root`.
pub fn tasks(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> Arc<dyn TaskDoor> {
    Arc::new(LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() })
}

/// The review reroute's dispatch door (fleetd-chat reach.rs, `Seams::supersede_review`): duty 8's
/// `Tasks::reroute_review` in process, as the administrator key's own identity, the machine caller every resident
/// dispatch write proves itself with, never a shelled `fab dispatch send`.
pub fn review_reroute(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> crate::residentpasses::ReviewDoor {
    let reader = Arc::clone(&tasks);
    let standing = Arc::clone(&tasks);
    let modes = Arc::clone(&tasks);
    let door = LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() };
    crate::residentpasses::ReviewDoor {
        authors: Arc::new(move |row: &str| reader.review_authors(row)),
        standing: Arc::new(move |row: &str, busy_s: f64, now: f64| standing.review_standing(row, busy_s, now)),
        supersede: Arc::new(move |row: &str, stalled: &str, reviewer: &str, why: &str| {
            door.as_admin("owner.run", Map::new(), |tasks, call| tasks.reroute_review(call, row, stalled, reviewer, why))?
        }),
        rations: Arc::new(move |seats: &[String]| modes.seat_rations(seats)),
    }
}

/// Duty 6's native task operator for `fleet friction autopilot` (`task.report`, `task.comment`, `task.update`),
/// reusing the front's administrator-key call seam (`LandTasks::call`).
pub fn friction_task_op(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> fleetd_hooks::friction::NativeTaskOp {
    let door = LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() };
    Arc::new(move |verb: &str, args: Vec<String>| door.call(verb, args))
}

pub fn comment_row(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> fleetd_seats::moodsub::CommentRow {
    let door = LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() };
    Arc::new(move |id: &str, text: &str| {
        if id.is_empty()
            || id.starts_with('-')
            || id.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
        {
            return Err(format!("invalid task id: {id:?}"));
        }
        door.call("comment", vec![id.to_owned(), text.to_owned()]).map(|_| ())
    })
}

impl LandTasks {
    fn settings(&self) -> crate::settings::Settings {
        crate::settings::Settings::load(&self.global).unwrap_or_else(|_| crate::settings::Settings::defaults())
    }

    fn identities(&self) -> &Identities {
        self.identities.get_or_init(|| Identities::at(&self.state_root, &self.global))
    }

    fn admin_caller(&self) -> Result<Value, String> {
        let (key, _) = fleetd_infra::fs::read_no_follow(
            &self.state_root.join(ADMIN_KEY_FILE),
            ADMIN_KEY_MAX_BYTES,
            false,
        )
        .map_err(|e| format!("the administrator key does not read ({ADMIN_KEY_FILE}: {e}); no task operation was confirmed"))?;
        let public = fleetd_infra::json::decode::<Value>(&key)
            .ok()
            .and_then(|doc| doc.get("public_key_hex").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| format!("{ADMIN_KEY_FILE} names no public key; no task operation was confirmed"))?;
        let identity = self
            .identities()
            .by_key(&public)
            .ok_or_else(|| "AUTH_DENIED: the administrator key is enrolled in no identity; no task operation was confirmed".to_owned())?;
        serde_json::to_value(&*identity).map_err(|e| e.to_string())
    }

    /// `act` over duty 8 with a call of `op` carrying `request`, as the administrator's identity, under `op`'s
    /// handler deadline.
    fn as_admin<T>(&self, op: &str, request: Map<String, Value>, act: impl FnOnce(&Tasks, &Call<'_>) -> T) -> Result<T, String> {
        let caller = self.admin_caller()?;
        let settings = self.settings();
        let timeout = settings
            .handler_deadlines
            .get(op)
            .copied()
            .unwrap_or(settings.handler_timeout);
        let now = Instant::now();
        let deadline = now
            .checked_add(timeout)
            .or_else(|| now.checked_add(MAX_DEADLINE_FALLBACK))
            .unwrap_or(now);
        let call = Call { op, request: &request, caller: Some(&caller), roster: self.identities(), deadline };
        Ok(act(&self.tasks, &call))
    }

    /// One `task.<verb>` with `args`, as the administrator's identity -> its stdout, or why it was refused.
    fn call(&self, verb: &str, args: Vec<String>) -> Result<String, String> {
        let op = format!("task.{verb}");
        let mut request = Map::new();
        request.insert("args".into(), json!(args));
        request.insert("cwd".into(), json!(self.global.to_string_lossy()));
        request.insert("whole".into(), json!(true));
        let reply = self.as_admin(&op, request, |tasks, call| tasks.call(call))?
            .map_err(|r| format!("native task port: {}{}", r.reason, r.detail.map(|d| format!(" ({d})")).unwrap_or_default()))?;
        said(&reply)
    }
}

impl TaskDoor for LandTasks {
    fn land_reviews(&self, tips: &std::collections::HashSet<&str>) -> Result<Vec<Value>, String> {
        // The resident book is keyed by dispatch id, not tip. Bound the join and never return a partial denominator.
        const MAX_JOIN_ROWS: usize = 100_000;
        self.tasks.with_dispatch_rows(|rows| {
            if rows.len() > MAX_JOIN_ROWS {
                return Err(format!("{} dispatch rows exceed the meter join bound {MAX_JOIN_ROWS}", rows.len()));
            }
            Ok(rows.values().filter(|r| r["kind"] == "review" && r["tip"].as_str().is_some_and(|t| tips.contains(t)))
                .map(|r| Value::Object([
                    "kind", "tip", "reviewed_tip", "land_ticket", "sender", "recipient", "author_family", "reviewer_family",
                    "repo_root", "status", "polarity", "ts", "verdict_ts", "close_reason", "cancelled_after_read", "retracted",
                    "superseded_by", "verdict_sender",
                ].into_iter().filter_map(|k| r.get(k).map(|v| (k.to_owned(), v.clone()))).collect())).collect())
        })?
    }

    fn state(&self, id: &str) -> Option<String> {
        self.tasks.state_of(id).ok().flatten()
    }

    fn row_project(&self, id: &str) -> Option<String> {
        self.tasks.row_strict(id).ok().flatten().and_then(|row| fleetd_tasks::commitproof::tagged_project(&row))
    }

    /// The land meter's daily dead-seat sweep (`fleetd_tasks::handoff::dead_seat_sweep`), run as the administrator key
    /// (the record's author is the sweep's own, `fleetd`) over the front's roster.
    fn sweep_dead_seats(&self) -> Result<(usize, Vec<String>), String> {
        let report = fleetd_tasks::handoff::dead_seat_sweep(&self.tasks, self.identities())?;
        let mut lines: Vec<String> = Vec::new();
        if report.moved > 0 {
            lines.push(format!("{} row(s) moved", report.moved));
        }
        if report.returned > 0 {
            lines.push(format!("{} row(s) returned to their seat when its rest ended", report.returned));
        }
        lines.extend(report.said.iter().cloned());
        lines.extend(report.why.iter().cloned());
        // Each row the sweep left on a dead or rested seat, with why: a pass that moves nothing still says what it saw.
        lines.extend(report.stayed.iter().map(|(id, why)| format!("{id} stays: {why}")));
        Ok((report.moved + report.returned, lines))
    }

    fn rests_changed_since(&self, since: f64) -> bool {
        fleetd_tasks::handoff::rests_changed_since(&self.tasks, since)
    }

    fn row_intent(&self, global: &Path, id: &str) -> Option<Result<fleetd_gates::land::never_ship::RowReading, String>> {
        if global != self.tasks.root() {
            return None;
        }
        Some(fleetd_gates::land::never_ship::row_from_native(id, self.tasks.native_row_intent(id)))
    }

    fn row_state(&self, global: &Path, id: &str) -> Option<Result<fleetd_gates::land::handed_in::TaskRowState, String>> {
        if global != self.tasks.root() {
            return None;
        }
        Some(self.tasks.row_strict(id).map(|row| fleetd_gates::land::handed_in::classify_task_row(row.as_ref())))
    }

    fn comment(&self, id: &str, text: &str) -> Result<(), String> {
        if id.is_empty()
            || id.starts_with('-')
            || id.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
        {
            return Err(format!("invalid task id: {id:?}"));
        }
        self.call("comment", vec![id.to_owned(), text.to_owned()]).map(|_| ())
    }

    fn row_grants_land(&self, global: &Path, id: &str, project: &str, seat: &str) -> Option<bool> {
        if global != self.tasks.root() {
            return None;
        }
        Some(
            self.tasks
                .row_strict(id)
                .ok()
                .flatten()
                .is_some_and(|row| fleetd_tasks::handoff::row_grants_land(global, &row, project, seat)),
        )
    }

    fn row_handed_land_by(&self, global: &Path, id: &str, project: &str, seat: &str) -> Option<Option<String>> {
        if global != self.tasks.root() {
            return None;
        }
        Some(
            self.tasks
                .row_strict(id)
                .ok()
                .flatten()
                .and_then(|row| fleetd_tasks::handoff::row_handed_land_by(global, &row, project, seat)),
        )
    }

    fn report(&self, f: &Filing) -> Result<String, String> {
        row_in(&self.call("report", report_args(f))?)
    }

    /// The land meter's observations enter through duty 8's machine write door (`Tasks::machine_observed`), not the
    /// op any wire caller can reach: the meter itself read the repo, compared the shas and measured the band, so the
    /// record is stamped `measured` — a rank no seat's word can mint and no request field can carry.
    fn observed(&self, id: &str, text: &str, close: bool, repo: Option<&Path>) -> Result<(), String> {
        if id.is_empty()
            || id.starts_with('-')
            || id.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
        {
            return Err(format!("invalid task id: {id:?}"));
        }
        let caller = self.admin_caller()?;
        let cwd = self.global.to_string_lossy().into_owned();
        self.tasks
            .machine_observed(id, text, close, repo, &caller, self.identities(), Some(cwd.as_str()))
            .map(|_| ())
    }

}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hardening-landtasks-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hardening_observed_rejects_flag_like_or_empty_task_id() {
        let dir = temp_dir("obs-id");
        let door = tasks(&dir, &dir, Arc::new(Tasks::open(&dir)));
        for bad in ["--close", "-h", "", "task/1 --close"] {
            let err = door.observed(bad, "note", false, None).unwrap_err();
            assert!(
                err.contains("invalid task id"),
                "id {bad:?} must be refused before admin key / CLI dispatch: {err}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardening_call_bounds_admin_key_file_read() {
        let dir = temp_dir("big-key");
        std::fs::write(dir.join(ADMIN_KEY_FILE), vec![b'x'; 128 * 1024]).unwrap();
        let door = tasks(&dir, &dir, Arc::new(Tasks::open(&dir)));
        let err = door.observed("task/1", "note", false, None).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.contains("bound"),
            "oversized admin-key.json must be rejected by bounded read: {err}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn never_ship_row_intent_reuses_resident_task_fold_without_rereading_follow_jsonl() {
        let dir = temp_dir("never-ship-rchar");
        let ledger = dir.join("follow.jsonl");
        let pad = "p".repeat(1800);
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 1..=1400u64 {
                let intent = if i == 1400 { "work" } else { "scale" };
                let row = json!({
                    "id": format!("task/{i}"),
                    "kind": "task",
                    "state": "open",
                    "at": 1_700_000_000.0 + i as f64,
                    "intent": intent,
                    "title": format!("row {i} {pad}"),
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 2_000_000, "fixture follow.jsonl must be > 2 MB (got {file_len})");

        let door = tasks(&dir, &dir, Arc::new(Tasks::open(&dir)));
        // Cold call warms Duty 8's resident fold.
        let cold = fleetd_gates::land::never_ship::row_in_with(&dir, "task/1400", Some(door.as_ref())).unwrap();
        assert_eq!(cold.intent.as_deref(), Some("work"));
        assert_eq!(cold.absent, None);

        // Warm calls must NOT re-read the multi-MB follow.jsonl from byte 0.
        let before = fleetd_infra::proc::thread_read_bytes().expect("read /proc/thread-self/io");
        for id in ["task/1400", "task/1", "task/700", "task/99999"] {
            let got = fleetd_gates::land::never_ship::row_in_with(&dir, id, Some(door.as_ref())).unwrap();
            if id == "task/1400" {
                assert_eq!(got.intent.as_deref(), Some("work"));
            } else if id == "task/99999" {
                assert_eq!(got.intent, None);
                assert!(got.absent.as_deref().is_some_and(|s| s.contains("is no row of")));
            } else {
                assert_eq!(got.intent.as_deref(), Some("scale"));
            }
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(
            warm_rchar < 256 * 1024,
            "4 warm never_ship::row_in_with calls read {warm_rchar} bytes from a {file_len}-byte follow.jsonl (must be < 256 KiB)"
        );

        // Appending a newer revision is observed incrementally without re-reading the file.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
            let row = json!({
                "id": "task/1",
                "kind": "task",
                "state": "open",
                "at": 1_700_009_999.0,
                "intent": "work",
                "title": "reclassified",
            });
            writeln!(f, "{row}").unwrap();
        }
        let before_inc = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let updated = fleetd_gates::land::never_ship::row_in_with(&dir, "task/1", Some(door.as_ref())).unwrap();
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_inc);
        assert_eq!(updated.intent.as_deref(), Some("work"));
        assert!(inc_rchar < 256 * 1024, "incremental tail refresh read {inc_rchar} bytes");

        // Fail closed on corrupt/unread line appended.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
            writeln!(f, "{{not-valid-json").unwrap();
        }
        let corrupt = fleetd_gates::land::never_ship::row_in_with(&dir, "task/1", Some(door.as_ref())).unwrap_err();
        assert!(corrupt.contains("do not decode"), "corrupt line must fail closed: {corrupt}");

        // Fail closed when ledger file disappears.
        std::fs::remove_file(&ledger).unwrap();
        let missing = fleetd_gates::land::never_ship::row_in_with(&dir, "task/1", Some(door.as_ref())).unwrap_err();
        assert!(missing.contains("no task record at"), "missing ledger must fail closed: {missing}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: refusal: LandTasks::row_state reads Duty 8's resident fold so closed/abandoned rows refuse and corrupt tails report unreadable
    #[test]
    fn closed_task_row_state_reads_resident_fold_and_surfaces_corrupt_tail() {
        let dir = temp_dir("row-state");
        let fab = dir.join("fab");
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": fab}).to_string()).unwrap();
        let ledger = dir.join("follow.jsonl");
        let open = json!({"id": "task/5", "kind": "task", "state": "open", "at": 1798100000.0, "by": "ann"});
        let closed = json!({"id": "task/6", "kind": "task", "state": "abandoned", "at": 1798107582.0, "by": "qwen", "closed": {"at": 1798107582.0, "by": "qwen", "why": "dropped"}});
        std::fs::write(&ledger, format!("{open}\n{closed}\n")).unwrap();

        let door = tasks(&dir, &dir, Arc::new(Tasks::open(&dir)));
        use fleetd_gates::land::handed_in::TaskRowState;
        assert_eq!(door.row_state(&dir, "task/5").unwrap().unwrap(), TaskRowState::Open);
        assert_eq!(door.row_state(&dir, "task/99").unwrap().unwrap(), TaskRowState::Absent);
        assert!(matches!(door.row_state(&dir, "task/6").unwrap().unwrap(), TaskRowState::Closed { abandoned: true, ref by, ref why, .. } if by == "qwen" && why == "dropped"));

        // Corrupt line surfaces as Err so fleet land enter lets it through aloud instead of reading a stale open row.
        std::fs::write(&ledger, format!("{open}\n{closed}\n{{corrupt\n")).unwrap();
        let err = door.row_state(&dir, "task/5").unwrap().unwrap_err();
        assert!(err.contains("do not decode"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: refusal: flag-like or whitespace task ids must be rejected before task.comment
    #[test]
    fn hardening_comment_row_rejects_flag_like_or_empty_task_id() {
        let dir = temp_dir("comment-id");
        let commenter = comment_row(&dir, &dir, Arc::new(Tasks::open(&dir)));
        for bad in ["--close", "-h", "", "task/1 --close"] {
            let err = commenter(bad, "mood: @a1 rated 3/5 (slow)").unwrap_err();
            assert!(err.contains("invalid task id"), "{bad:?} -> {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
