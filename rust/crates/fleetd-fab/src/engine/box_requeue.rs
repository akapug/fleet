//! Attempt requeue and node-vs-job end diagnosis (`JobEngine` helpers): disk full, box guard stop,
//! lost node / input layout failure, OOM, RAM tmp full, node setup refusal (`exit 97`), and missing tool (`126`/`127`).

use super::{ExecutionOutput, ExecutionRequest, Executor, JobEngine, LOST_NODE_KEY};
use crate::node_runner::{self, TerminalResources};
use crate::store::{JobState, StoreSnapshot};
use crate::{ErrorCode, FabConfig, FabError};
use serde_json::json;

impl JobEngine {
    pub(super) fn try_disk_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, line: &str, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(hot_free_bytes) = Self::hot_disk_below_floor(term.as_ref(), config) else { return false; };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("disk_full"))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("infra:disk_full on {} (exit {}: {}; its hot disk {} MB free at exit): moved to another node", req.host, output.exit_code, line, hot_free_bytes >> 20);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("disk_full", json!({ "exit": output.exit_code, "line": line })), "DISK_FULL_REPLACED",
            json!({ "outcome": "DISK_FULL_REPLACED", "job_id": req.job_id, "full_node": req.host, "exit_code": output.exit_code, "line": line }), true, config, ts);
        true
    }

    /// The guard of the box that stopped this attempt, by the box's own record (`.stopped`), once nothing of it runs.
    fn box_stopped(terminal: Option<&TerminalResources>) -> Option<&node_runner::BoxStop> {
        terminal.filter(|tr| tr.cgroup_empty).and_then(|tr| tr.stopped_by.as_ref())
    }

    fn box_stop_reason(stop: &node_runner::BoxStop, host: &str) -> String {
        format!("infra:box_guard: {} stopped it on {host} because the box ran short of memory; this job held {} MB. It is no verdict on the job", stop.by, stop.held_bytes >> 20)
    }

    fn oom_facts(k: &node_runner::OomKill, host: &str) -> String {
        format!("out_of_memory: the kernel killed a process of it on {host}: {} met its memory limit of {} MB; the biggest user was {} with {} MB, this job held {} MB at most",
            k.limit, k.limit_bytes >> 20, k.biggest, k.biggest_bytes >> 20, k.held_bytes >> 20)
    }

    fn oom_reason(k: &node_runner::OomKill, host: &str) -> String {
        format!("infra:{}{}", Self::oom_facts(k, host), if k.limit == "job" { " (the limit is its own)" } else { ". It is no verdict on the job" })
    }

    /// A guard stop takes precedence. Otherwise a confirmed job cap, unlike a shared limit,
    /// is conclusive on the first attempt, even when the job also filled its RAM tmp.
    pub(super) fn job_memory_limit(r: &TerminalResources) -> bool {
        r.cgroup_empty && r.stopped_by.is_none() && r.oom.as_ref().is_some_and(|k| k.limit == "job")
    }

    /// Whether the job itself met the limit: its own one, or one it held at least half of and more than any other unit.
    fn oom_by_itself(k: &node_runner::OomKill) -> bool {
        k.limit == "job" || (k.biggest == "this-job" && k.held_bytes > 0 && k.held_bytes.saturating_mul(2) >= k.limit_bytes)
    }

    /// Whether the attempt's RAM tmp had filled: fab chose its size, so memory it met then was not all the job's own.
    fn ram_tmp_full(r: &TerminalResources) -> bool { r.tmp.as_ref().is_some_and(|t| t.full) }

    /// Why an attempt whose cgroup refused new tasks (`pids.events` `max > 0`) is the job's own end:
    /// it hit its task bound, so it must not requeue to exhaust another node.
    pub(super) fn pids_max_own_end(snap: &StoreSnapshot, req: &ExecutionRequest) -> Option<String> {
        let hit = snap.attempts.get(&req.attempt_id)
            .and_then(|a| serde_json::from_value::<TerminalResources>(a.extra.get("terminal_resources")?.clone()).ok())?
            .pids_max?;
        Some(if hit.limit > 0 {
            format!(
                "tasks_max: this job met its task bound of {} on {} (job.tasks_max, more by a thirty-second of it for each core past 32; pids.events max {}): new processes or threads were refused",
                hit.limit, req.host, hit.events
            )
        } else {
            format!(
                "tasks_max: this job met its task bound on {} (job.tasks_max; pids.events max {}): new processes or threads were refused",
                req.host, hit.events
            )
        })
    }

    /// A shared limit needs two attempts that took the memory themselves, neither with a filled RAM tmp.
    pub(super) fn oom_own_end(snap: &StoreSnapshot, req: &ExecutionRequest) -> Option<String> {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| serde_json::from_value::<TerminalResources>(a.extra.get("terminal_resources")?.clone()).ok())?;
        let kill = term.oom.as_ref()?;
        if Self::job_memory_limit(&term) {
            let need = snap.jobs.get(&req.job_id).map_or(0, Self::memory_need_of);
            return Some(format!("{} (limit_bytes={}, memory_need_bytes={need}). Held to its own limit; estimated need {} MiB. If the job needs more, request --memory-gb G within the node and isolation limits", Self::oom_facts(kill, &req.host), kill.limit_bytes, need >> 20));
        }
        if !term.cgroup_empty || term.stopped_by.is_some() || Self::ram_tmp_full(&term) || !Self::oom_by_itself(kill) { return None; }
        snap.attempts.values()
            .filter(|a| a.job_id == req.job_id && !a.extra.get("terminal_resources")
                .and_then(|r| serde_json::from_value(r.clone()).ok()).is_some_and(|r| Self::ram_tmp_full(&r)))
            .filter_map(|a| serde_json::from_value::<node_runner::OomKill>(a.extra.get("oom_killed")?.clone()).ok())
            .any(|k| Self::oom_by_itself(&k))
            .then(|| format!("{}. It took that memory itself, as an attempt of it before did: the end is its own", Self::oom_facts(kill, &req.host)))
    }

    /// Why a failed attempt's end is its node's and no verdict on the job, by the node's own record of an attempt nothing of
    /// which runs: the box's guard or the kernel took its memory, or its RAM tmp filled. None: the end is the job's own.
    pub(super) fn node_end(terminal: Option<&TerminalResources>, host: &str, target_ram_full: bool) -> Option<String> {
        if let Some(stop) = Self::box_stopped(terminal) { return Some(Self::box_stop_reason(stop, host)); }
        if let Some(k) = terminal.filter(|r| r.cgroup_empty).and_then(|r| r.oom.as_ref()) { return Some(Self::oom_reason(k, host)); }
        if Self::lent_packages_end(terminal) {
            return Some(format!("infra:lent_packages on {host}: it took away the prepared packages fab lent it. It is no verdict on the job"));
        }
        if target_ram_full {
            return Some(format!("infra:target_ram_full on {host}: warm target in RAM filled mid-build. It is no verdict on the job"));
        }
        terminal.and_then(|r| r.tmp.as_ref()).filter(|t| t.full).map(|t| crate::job_tmp::full_reason(t, host))
    }

    /// An attempt the box's own guard stopped to save the box runs once more, on another node. Who never leaves its
    /// node stays here too (`fixed_to_its_node`). A job that declared its wall moves: unlike an overrun it has wall
    /// left, and takes that with it. -> false when it may not move: it then ends FAILED with the reason.
    pub(super) fn try_box_stop_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(stop) = Self::box_stopped(term.as_ref()) else { return false };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && !snap.attempts.values().any(|a| a.job_id == req.job_id && (a.extra.contains_key("box_stopped") || a.extra.contains_key("no_packages")))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("{}: moved to another node", Self::box_stop_reason(stop, &req.host));
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("box_stopped", json!(stop)), "BOX_STOP_REPLACED",
            json!({ "outcome": "BOX_STOP_REPLACED", "job_id": req.job_id, "from": req.host, "by": stop.by, "held_bytes": stop.held_bytes }), true, config, ts);
        true
    }

    /// A job's box went away under its running attempt (ssh session lost, adopted attempt ended without its exit, box
    /// restarted; `node_runner.rs`'s `Unavailable` errors), or could not lay out its input
    /// before its command ran. The attempt is stopped and the job runs again once on another node, marked `node_lost`, told why (`last_reason`). The loss is no verdict on the job: the reason carries an infra
    /// word and `requeue_job_record` clears the failure class, so the job is ACCEPTED again, not FAILED. A job that may
    /// not run twice (tries spent, pinned, or already moved off a lost node) stays FAILED with its reason. -> false then.
    pub(super) fn try_lost_node_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, err: &FabError, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key(LOST_NODE_KEY))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let attempt = snap.jobs.get(&req.job_id).map_or(0, |j| j.attempt_count);
        let what = if err.code == ErrorCode::Unavailable { "node lost" } else { "its input could not be laid out" };
        let reason = format!("{what} on {} ({})", req.host, err.message);
        Self::back_to_queue(snap, req, None, None, &reason, (LOST_NODE_KEY, json!({ "from": req.host, "attempt": attempt })), "LOST_NODE_REPLACED",
            json!({ "outcome": "LOST_NODE_REPLACED", "job_id": req.job_id, "from": req.host, "attempt": attempt }), true, config, ts);
        true
    }

    /// An attempt killed for memory outside its own cap (`TerminalResources::oom`) runs once more: on another node when
    /// one can take it, else on this one when its memory admits the job again (a pinned job, a fleet of one). Who never
    /// leaves its node does not run again, as on a guard's stop. -> false when it may not, or did already.
    pub(super) fn try_oom_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some((kill, tmp)) = term.filter(|r| r.cgroup_empty && !Self::job_memory_limit(r)).and_then(|r| Some((r.oom?, r.tmp.filter(|t| t.full)))) else { return false };
        let Some(job) = snap.jobs.get(&req.job_id).filter(|job| job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested
            && job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
            && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("oom_killed"))) else { return false };
        let moved = Self::movable_off(snap, job, req, executor, config);
        let reason = format!("{}: {}", Self::oom_reason(&kill, &req.host), if moved { "moved to another node" } else { "run again here once its memory admits it" });
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("oom_killed", json!(kill)), "OOM_KILL_REPLACED",
            json!({ "outcome": "OOM_KILL_REPLACED", "job_id": req.job_id, "from": req.host, "moved": moved, "kill": kill }), moved, config, ts);
        // A RAM tmp it had filled was memory of the job too: it runs again with its tmp on disk (`try_tmp_full_requeue`).
        if let (Some(t), Some(job)) = (tmp, snap.jobs.get_mut(&req.job_id)) {
            crate::job_tmp::mark_filled(job, &req.attempt_id, crate::job_tmp::TmpUse { peak_bytes: t.peak_bytes, size_bytes: t.size_bytes, full: true, at_ms: ts });
        }
        true
    }

    /// An attempt whose box refused before user work (`exit 97` from fabd-node bwrap/env/view setup) runs once more on
    /// another node. Never requeued twice: a bad job mount/volume stays FAILED (infra) on the second box.
    pub(super) fn try_box_setup_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("box_setup"))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("infra:box_setup on {} (exit 97): the node refused before work: moved to another node", req.host);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("box_setup", json!({ "from": req.host, "exit": output.exit_code })), "BOX_SETUP_REPLACED",
            json!({ "outcome": "BOX_SETUP_REPLACED", "job_id": req.job_id, "from": req.host, "exit": output.exit_code }), true, config, ts);
        true
    }

    /// The same missing command can be reported as a package on one node and a tool on the next.
    /// Together they get one move, and only if placement can still grant another attempt.
    pub(super) fn prior_missing_move<'a>(snap: &'a StoreSnapshot, req: &ExecutionRequest) -> Option<&'a serde_json::Value> {
        snap.attempts.values().filter(|a| a.job_id == req.job_id)
            .find_map(|a| a.extra.get("lacks_tool").or_else(|| a.extra.get("no_packages")))
    }

    fn can_move_missing(snap: &StoreSnapshot, req: &ExecutionRequest, executor: &dyn Executor, config: &FabConfig) -> bool {
        snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && Self::prior_missing_move(snap, req).is_none()
                && Self::movable_off(snap, job, req, executor, config)
        })
    }

    /// An attempt that failed with exit 126/127 and a missing-tool diagnostic in its log runs once more on another node.
    pub(super) fn try_lacks_tool_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        if !matches!(output.exit_code, 126 | 127) || !Self::can_move_missing(snap, req, executor, config) { return false; }
        let reason = format!("infra:lacks_tool on {} (exit {}): the box lacked a required tool: moved to another node", req.host, output.exit_code);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("lacks_tool", json!({ "from": req.host, "exit": output.exit_code })), "LACKS_TOOL_REPLACED",
            json!({ "outcome": "LACKS_TOOL_REPLACED", "job_id": req.job_id, "from": req.host, "exit": output.exit_code }), true, config, ts);
        true
    }

    /// An attempt that filled its RAM tmp and failed, or a test's that ended 0, runs once more with its tmp on disk (crate::job_tmp): fab chose the size,
    /// so the end is no verdict on the job. It stays free to run on the same node, whose disk is not what filled, so a pinned
    /// job and a gate run again too, each with its whole declared wall. -> false when it may not, or did already.
    pub(super) fn try_tmp_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(t) = term.filter(|r| r.cgroup_empty).and_then(|r| r.tmp).filter(|t| t.full) else { return false };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested
            && job.attempt_count < config.max_job_attempts && crate::job_tmp::filled(&job.extra).is_none()
            // Ended 0, only a test runs again: a build or a landing that ended 0 may have done what is not done twice.
            && (output.exit_code != 0 || job.extra.get("kind").and_then(serde_json::Value::as_str).is_none_or(|k| k == "TEST")));
        if !eligible { return false; }
        let reason = format!("{}: run again with its tmp on disk", crate::job_tmp::full_reason(&t, &req.host));
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("ram_tmp_full", json!(t)), "RAM_TMP_FULL_REPLACED",
            json!({ "outcome": "RAM_TMP_FULL_REPLACED", "job_id": req.job_id, "from": req.host, "size_bytes": t.size_bytes, "peak_bytes": t.peak_bytes }), false, config, ts);
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            crate::job_tmp::mark_filled(job, &req.attempt_id, crate::job_tmp::TmpUse { peak_bytes: t.peak_bytes, size_bytes: t.size_bytes, full: true, at_ms: ts });
        }
        true
    }

    /// Whether the prepared packages it was lent ended the attempt: it took them away, and their mount stays (crate::pkg_base).
    pub(super) fn lent_packages_end(terminal: Option<&TerminalResources>) -> bool { terminal.is_some_and(|r| r.target_ram_full == Some(3)) }

    /// Whether the job lives from prepared packages and its node had none: it names no install, and none stood at its end (crate::pkg_base).
    pub(super) fn no_packages_end(snap: &StoreSnapshot, req: &ExecutionRequest, terminal: Option<&TerminalResources>) -> bool {
        terminal.is_some_and(|r| r.target_ram_full == Some(4)) && snap.jobs.get(&req.job_id).is_some_and(|job| !super::shared_fill::installs(&job.command))
    }

    /// What is true of such a job where its end stands: pinned, no other node, or none there either.
    pub(super) const NO_PACKAGES_LINE: &str = "this job ran without prepared packages on this node: put pnpm install --frozen-lockfile --prefer-offline before it";

    /// -> false when it may not move, or did already.
    pub(super) fn try_no_packages_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        // A box stop and a package miss must not take turns moving the same job.
        if !Self::can_move_missing(snap, req, executor, config)
            || snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("box_stopped")) { return false; }
        let reason = format!("infra:no_packages on {} (exit {}): it installs nothing and this node has no packages prepared for it: moved to another node", req.host, output.exit_code);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("no_packages", json!({ "from": req.host, "exit": output.exit_code })), "NO_PACKAGES_REPLACED",
            json!({ "outcome": "NO_PACKAGES_REPLACED", "job_id": req.job_id, "from": req.host, "exit": output.exit_code }), true, config, ts);
        true
    }

    /// An attempt that lost what fab lent it runs again on the same node without it (`target_ram_fallback = true`), never a red job: its
    /// RAM-backed warm target (`<hot>/target-ram`) or its layer in RAM filled mid-build, or it took its prepared packages away. A
    /// test that did that and ended 0 runs again too: `(rm -rf node_modules && install && test) | tail` tested nothing.
    pub(super) fn try_target_ram_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, packages: bool, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested
            && job.attempt_count < config.max_job_attempts
            && job.extra.get("target_ram_fallback").and_then(serde_json::Value::as_bool) != Some(true));
        if !eligible { return false; }
        let (key, outcome, reason) = if packages {
            ("lent_packages", "LENT_PACKAGES_REPLACED", format!("infra:lent_packages on {} (exit {}): it took away the prepared packages fab lent it; it runs again and installs its own", req.host, output.exit_code))
        } else {
            ("target_ram_full", "TARGET_RAM_FULL_REPLACED", format!("infra:target_ram_full on {} (exit {}): warm target in RAM filled mid-build; falling back to NVMe target", req.host, output.exit_code))
        };
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, (key, json!({ "from": req.host, "exit": output.exit_code })), outcome,
            json!({ "outcome": outcome, "job_id": req.job_id, "from": req.host, "exit_code": output.exit_code }), false, config, ts);
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            job.extra.insert("target_ram_fallback".to_owned(), json!(true));
        }
        true
    }
}
