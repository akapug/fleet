//! The front links both duties, so it is the one place that joins them.

use crate::auth::Identities;
use crate::keys::ADMIN_KEY_FILE;
use fleetd_gates::land::ports::{Filing, LandedStamp, TaskDoor};
use fleetd_infra::duty::{Call, Duty};
use fleetd_tasks::Tasks;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const ADMIN_KEY_MAX_BYTES: u64 = 64 * 1024;
const MAX_DEADLINE_FALLBACK: Duration = Duration::from_secs(86_400);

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
    let door = LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() };
    crate::residentpasses::ReviewDoor {
        authors: Arc::new(move |row: &str| reader.review_authors(row)),
        supersede: Arc::new(move |row: &str, stalled: &str, reviewer: &str, why: &str| {
            door.as_admin("owner.run", Map::new(), |tasks, call| tasks.reroute_review(call, row, stalled, reviewer, why))?
        }),
    }
}

/// Duty 6's native task operator for `fleet friction autopilot` (`task.report`, `task.comment`, `task.update`),
/// reusing the front's administrator-key call seam (`LandTasks::call`).
pub fn friction_task_op(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> fleetd_hooks::friction::NativeTaskOp {
    let door = LandTasks { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks, identities: OnceLock::new() };
    Arc::new(move |verb: &str, args: Vec<String>| door.call(verb, args))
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
        let exit = reply.get("exit").and_then(Value::as_i64).ok_or("native task port returned an invalid response")?;
        let text = |k: &str| reply.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        if exit != 0 {
            let said = if text("stderr").trim().is_empty() { text("stdout") } else { text("stderr") };
            return Err(said.trim().lines().last().unwrap_or("native task refused").chars().take(300).collect());
        }
        Ok(text("stdout"))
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

    fn report(&self, f: &Filing) -> Result<String, String> {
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
        let out = self.call("report", args)?;
        out.split(|c: char| c.is_whitespace() || c == ':')
            .find(|w| w.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
            .map(str::to_owned)
            .ok_or_else(|| format!("the report door named no row: {}", out.trim().chars().take(200).collect::<String>()))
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

    fn stamp_landed(&self, id: &str, rec: Value, by: &str) -> Result<Option<LandedStamp>, String> {
        match self.tasks.stamp_landed(id, rec, by)? {
            fleetd_tasks::landstamp::LandStampOutcome::NoGoLive { why, .. } => Ok(Some(LandedStamp::NoGoLive { why })),
            fleetd_tasks::landstamp::LandStampOutcome::Stamped { wrote, go_live, room, owner, .. } => {
                Ok(Some(LandedStamp::Stamped { wrote, go_live, room, owner }))
            }
        }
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
}
