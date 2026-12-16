//! Gen3-compatible `fabd` binary lifecycle: CLI parsing (`fleetd_infra::argv`),
//! production-root refusal, Gen3 `fabd.json` + `defaults.json` settings loading,
//! `init` domain bootstrap, and `serve` Unix socket + `SIGTERM`/`SIGINT` drain.

use crate::{
    FabConfig, FabService, DEFAULT_CONFIG_FILE_NAME, DEFAULT_LOCK_FILE_NAME,
    DEFAULT_SOCKET_FILE_NAME, DEFAULT_STATE_FILE_NAME, LAND_RESERVE_WILDCARD_HOST,
};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use fleetd_infra::argv::{
    parse, Arity, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption,
    ValueForm,
};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::signals::ControlSignals;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Relative socket path inside a Gen3 `fabd` state root (`fabd/service.py:25`).
pub const GEN3_SOCKET_REL: &str = "run/fabd.sock";
/// Relative bridge socket path inside a Gen3 `fabd` state root (`fabd/server.py`).
pub const GEN3_BRIDGE_REL: &str = "run/bridge.sock";
/// Readiness poll step for the accept thread binding `fabd.sock`, and the cap it waits (`DEFAULT_STARTUP_WAIT_MS`
/// in the crate root, a named default rather than the 5 s literal that a loaded node outran).
const BIND_POLL: Duration = Duration::from_millis(5);
const BIND_WAIT: Duration = Duration::from_millis(crate::DEFAULT_STARTUP_WAIT_MS);

const PRODUCTION_HOME_NAMES: &[&str] = &[".fab", "fab", ".fleet"];
// An affirmative reply, not just exit zero; the follower may be checking an older release.
pub(crate) const SCHEMA_CHECK_OK: &str = "fabd-schema/1 compatible\n";

const USAGE: &str = "\
usage: fabd [--state-root PATH] [--socket PATH] [--settings PATH] <init|serve|check|check-schema|admin|client-init> [options]

subcommands:
  init         create a new domain on the bound state root
  serve        run FabService on fabd.sock until SIGTERM/SIGINT
  check        read-only preflight verifying state root, settings, and lock
  check-schema compare this fabd with the SQLite authority only; no settings, credentials, or writer lock
  admin        send one domain-admin RPC over FABD_SOCKET
  client-init  create a client binding directory and print its SSH public key

options:
  --state-root PATH   state root directory (aliases: --data-dir, --root; env: FABD_STATE_ROOT)
  --socket PATH       override Unix socket path (alias: --sock; default: <state-root>/run/fabd.sock)
  --settings PATH     optional JSON settings file overlaying fabd.json policy
  --check             read-only preflight check (same as 'check' subcommand)
  --node-ssh-config PATH  serve: explicit SSH config for registered remote node probes
  --name NAME         domain name for init (default: fabd)
  --if-absent         init succeeds without overwriting an existing fabd.json
  -h, --help          show this help message";

const FLAGS: &[FlagSpec<'static>] = &[
    FlagSpec {
        name: "--help",
        aliases: &["-h"],
        arity: Arity::Switch,
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--state-root",
        aliases: &["--data-dir", "--root"],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--socket",
        aliases: &["--sock"],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--settings",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--name",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--if-absent",
        aliases: &[],
        arity: Arity::Switch,
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--nodes-file",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--node-root",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--exclude-host",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::All,
    },
    FlagSpec {
        name: "--gateway-port",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--gateway-bind",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--admin-public-key",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--node-ssh-config",
        aliases: &[],
        arity: Arity::Value(ValueForm::Either(NextValue::Any)),
        repeat: Repeat::Last,
    },
    FlagSpec {
        name: "--nodes-file-live",
        aliases: &[],
        arity: Arity::Switch,
        repeat: Repeat::Last,
    },
    FlagSpec { name: "--check", aliases: &[], arity: Arity::Switch, repeat: Repeat::Last },
];

const GRAMMAR: Grammar<'static> = Grammar {
    flags: FLAGS,
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

/// Resolve a path lexically without requiring the target to already exist,
/// canonicalizing the deepest existing ancestor so symlinks into production roots are caught.
fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            let mut out = real;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) => cur = parent,
                    None => return abs,
                }
            }
            None => return abs,
        }
    }
}

/// Production estate directories that `fabd` refuses to bind (`fabd/service.py:29`).
pub fn production_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            let home_path = PathBuf::from(home);
            for name in PRODUCTION_HOME_NAMES {
                roots.push(resolve_existing_prefix(&home_path.join(name)));
            }
        }
    }
    if let Ok(extra) = std::env::var("FABD_PRODUCTION_ROOTS") {
        for part in std::env::split_paths(&extra) {
            if !part.as_os_str().is_empty() {
                roots.push(resolve_existing_prefix(&part));
            }
        }
    }
    roots
}

/// The one folder inside a production root a fresh install's own fabd may use: `<home>/.fab/fabd`, made by
/// `scripts/install` / `fab init-local` (a fresh install keeps all Fab state under `~/.fab`). It is permitted only when
/// the root is a home's `.fab` itself; `FABD_PRODUCTION_ROOTS` and the rest of `~/.fab` stay refused, as does a hub's
/// own live estate (which keeps its fabd elsewhere, e.g. `~/fabd-rb/state`).
fn installs_own_fabd(root: &Path, real: &Path) -> bool {
    root.file_name().is_some_and(|n| n == ".fab") && (real == root.join("fabd") || real.starts_with(root.join("fabd")))
}

/// Refuse any binding whose resolved path lies inside a production root (`fabd/service.py:38`), except the fresh
/// install's own data folder `<home>/.fab/fabd` ([`installs_own_fabd`]).
pub fn refuse_production_binding(path: &Path, what: &str) -> Result<(), String> {
    let real = resolve_existing_prefix(path);
    for root in production_roots() {
        if installs_own_fabd(&root, &real) {
            continue;
        }
        if real == root || real.starts_with(&root) {
            return Err(format!(
                "fabd: REFUSED: {what} {} resolves into production's {}; nothing was written",
                path.display(),
                root.display()
            ));
        }
    }
    Ok(())
}

fn value_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

fn value_usize(v: &Value) -> Option<usize> {
    value_u64(v).and_then(|n| usize::try_from(n).ok())
}

fn value_u32(v: &Value) -> Option<u32> {
    value_u64(v).and_then(|n| u32::try_from(n).ok())
}

/// Parse `<host>=<whole number >= 1>` reserve word lists (`fab.land_reserve`, `fab.land_disk_reserve_gb`).
/// Rejects non-arrays, non-strings, whitespace in host, non-digit/zero values, or duplicate hosts.
pub(crate) fn parse_reserve_words<T>(key: &str, v: &Value) -> Result<BTreeMap<String, T>, String>
where
    T: FromStr + PartialOrd + From<u8>,
{
    let arr = v
        .as_array()
        .ok_or_else(|| format!("policy.{key} must be an array of '<host>=<count>' strings"))?;
    let mut out = BTreeMap::new();
    for item in arr {
        let word = item
            .as_str()
            .ok_or_else(|| format!("policy.{key} entry must be a string"))?;
        let Some((host, raw_val)) = word.split_once('=') else {
            return Err(format!(
                "policy.{key}: '{word}' is not a distinct <host>=<whole number of 1 or more>"
            ));
        };
        if host.is_empty()
            || host.chars().any(char::is_whitespace)
            || raw_val.is_empty()
            || !raw_val.bytes().all(|b| b.is_ascii_digit())
            || out.contains_key(host)
        {
            return Err(format!(
                "policy.{key}: '{word}' is not a distinct <host>=<whole number of 1 or more>"
            ));
        }
        let parsed = raw_val
            .parse::<T>()
            .map_err(|_| format!("policy.{key}: '{word}' count out of range"))?;
        if parsed < T::from(1u8) {
            return Err(format!(
                "policy.{key}: '{word}' count must be 1 or more (use [] to disable)"
            ));
        }
        out.insert(host.to_owned(), parsed);
    }
    Ok(out)
}

/// Parse `fab.reserve_priorities`: distinct non-empty safe priority tokens (`[]` disables priority-based reserve).
fn parse_reserve_priorities(key: &str, v: &Value) -> Result<Vec<String>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("policy.{key} must be an array of priority names"))?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for item in arr {
        let name = item
            .as_str()
            .ok_or_else(|| format!("policy.{key} entries must be strings"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!("policy.{key}: invalid priority name '{name}'"));
        }
        let lower = name.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(format!("policy.{key}: duplicate priority name '{name}'"));
        }
        out.push(name.to_owned());
    }
    Ok(out)
}

fn apply_policy_entry(cfg: &mut FabConfig, k: &str, v: &Value) -> Result<(), String> {
    match k {
            "domain_id" | "domain_name" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    cfg.domain_id = s.to_owned();
                }
            }
            "stream.max_connections" | "max_connections" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.max_connections = n;
                }
            }
            "stream.max_connections_per_principal" => if let Some(n) = value_usize(v).filter(|n| *n > 0) { cfg.max_connections_per_principal = n; }
            "wait.mux_max_jobs" => if let Some(n) = value_usize(v) { cfg.wait_mux_max_jobs = n; }
            "scoreboard.seat_unknown_max_share" => if let Some(f) = v.as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)) { cfg.seat_unknown_max_share = f; }
            "scoreboard.autorun_reattach_attempts" => if let Some(n) = value_usize(v) { cfg.autorun_reattach_attempts = n.min(10); }
            "stream.max_waits" | "wait.max_waits" | "max_waits" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.max_waits = n;
                }
            }
            "dispatch.inventory_poll_s" => {
                if let Some(s) = v.as_f64().filter(|s| *s > 0.0) {
                    cfg.dispatch_poll_ms = (s * 1000.0).round().max(1.0) as u64;
                }
            }
            "node.book_drain_max_hours" => {
                if let Some(h) = v.as_f64().filter(|h| h.is_finite() && *h > 0.0) {
                    cfg.booking_drain_max_secs = (h * 3600.0).round().max(1.0) as u64;
                }
            }
            "node.book_max_hours" => { cfg.book_max_hours = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?; }
            "node.book_ended_list_hours" => { cfg.book_ended_list_hours = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?; }
            "placement.measured_speed_min_wall_s" => {
                cfg.measured_speed_min_wall_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a whole number of seconds (0 keeps every command)"))?;
            }
            "placement.measured_speed_half_life_s" => {
                cfg.measured_speed_half_life_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a whole number of seconds (0 turns the measured speed off)"))?;
            }
            "placement.measured_speed_prior" => {
                cfg.measured_speed_prior = v.as_f64().filter(|f| f.is_finite() && *f > 0.0)
                    .ok_or_else(|| format!("policy.{k} must be a positive number of comparisons"))?;
            }
            "placement.measured_speed_factor_min" | "placement.measured_speed_factor_max" => {
                let f = v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| format!("policy.{k} must be a positive factor"))?;
                let (min, max) = if k.ends_with("_min") { (f, cfg.measured_speed_factor_max) } else { (cfg.measured_speed_factor_min, f) };
                if min > max {
                    return Err(format!("policy.{k} {f} leaves placement.measured_speed_factor_min {min} above _max {max}"));
                }
                (cfg.measured_speed_factor_min, cfg.measured_speed_factor_max) = (min, max);
            }
            "placement.finish_runs_kept" => {
                cfg.finish_runs_kept = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?;
            }
            "placement.rank_tie_margin" => {
                let m = v.as_f64().filter(|f| f.is_finite() && (0.0..1.0).contains(f))
                    .ok_or_else(|| "policy.placement.rank_tie_margin must be a fraction from 0 to under 1 (0: measured work alone decides)".to_owned())?;
                cfg.rank_tie_margin = m;
            }
            "job.silence_s" => { cfg.job_silence_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "job.silence_busy_cpu_s" => { cfg.job_silence_busy_cpu_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "job.silence_declared_max_s" => { cfg.job_silence_declared_max_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "job.silent_snapshot_bytes" => { cfg.job_silent_snapshot_bytes = value_usize(v).filter(|n| *n >= 1024).ok_or_else(|| format!("policy.{k} must be an integer >= 1024"))?; }
            "wait.max_ms" | "job_wait_max_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.job_wait_max_ms = n;
                    cfg.job_wait_default_timeout_ms = n;
                }
            }
            "job_wait_default_timeout_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.job_wait_default_timeout_ms = n;
                }
            }
            "job_wait_poll_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.job_wait_poll_ms = n;
                }
            }
            "service.drain_s" | "drain_wait_s" => {
                if let Some(n) = value_u64(v) {
                    cfg.drain_wait_s = n;
                }
            }
            "drain_poll_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.drain_poll_ms = n;
                }
            }
            "stop_drain_fraction" => {
                if let Some(f) = v.as_f64().filter(|f| *f > 0.0 && *f <= 1.0) {
                    cfg.stop_drain_fraction = f;
                }
            }
            "input.read_timeout_s" => {
                if let Some(s) = value_u64(v).filter(|s| *s > 0) {
                    cfg.conn_io_timeout_ms = s.saturating_mul(1_000);
                }
            }
            "conn_io_timeout_ms" => {
                if let Some(ms) = value_u64(v).filter(|ms| *ms > 0) {
                    cfg.conn_io_timeout_ms = ms;
                }
            }
            "full_refusal_timeout_ms" => {
                if let Some(ms) = value_u64(v).filter(|ms| *ms > 0) {
                    cfg.full_refusal_timeout_ms = ms;
                }
            }
            "conn_stack_bytes" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.conn_stack_bytes = n;
                }
            }
            "max_frame_bytes" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.max_frame_bytes = n;
                }
            }
            "stream_chunk_bytes" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.stream_chunk_bytes = n;
                }
            }
            "read.page_bytes" | "log.tail_bytes" | "log_page_bytes" => {
                if let Some(n) = value_usize(v).filter(|n| *n > 0) {
                    cfg.log_page_bytes = n;
                }
            }
            "source.object_haves_max" | "object_haves_max" => {
                if let Some(n) = value_usize(v) {
                    cfg.object_haves_max = n;
                }
            }
            "client.pack_threads" | "pack_threads" => {
                if let Some(n) = value_u32(v).filter(|n| *n > 0) {
                    cfg.pack_threads = n;
                }
            }
            "dispatch.max_tries" | "max_job_attempts" => {
                if let Some(n) = value_u32(v).filter(|n| *n > 0) {
                    cfg.max_job_attempts = n;
                }
            }
            "node.stop_timeout_s" | "default_job_timeout_secs" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.default_job_timeout_secs = n;
                }
            }
            // gen3 fabd/defaults.json: input.max_bytes caps ONE input; input.blob_store_max_bytes the store of them all
            // (gen5 read the first as the second until 12-12); input.retention_min, 0 for no age limit.
            "input.max_bytes" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.input_max_bytes = n;
                }
            }
            "input.blob_store_max_bytes" | "input_cache_max_bytes" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.input_blob_store_max_bytes = n;
                }
            }
            "input.retention_min" => {
                if let Some(n) = value_u64(v) {
                    cfg.input_retention_min = n;
                }
            }
            // GiB the inputs' disk keeps free (0: off): an upload evicts unheld inputs to keep it, else refuses.
            "input.store_min_free_gb" => {
                if let Some(n) = value_u64(v) {
                    cfg.input_store_min_free_gb = n;
                }
            }
            "scratch_max_bytes" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.scratch_max_bytes = n;
                }
            }
            "land_reserve_cores" => {
                if let Some(n) = value_u32(v) {
                    cfg.land_reserve_cores = n;
                }
            }
            "state_file_mode" => {
                if let Some(n) = value_u32(v).filter(|n| *n > 0) {
                    cfg.state_file_mode = n;
                }
            }
            "lock_wait_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.lock_wait_ms = n;
                }
            }
            "lock_poll_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.lock_poll_ms = n;
                }
            }
            "executor_poll_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.executor_poll_ms = n;
                }
            }
            "fab.scheduler_role" | "scheduler_role" => {
                if let Some(s) = v.as_str() {
                    if s.eq_ignore_ascii_case("worker") {
                        cfg.scheduler_role = crate::SchedulerRole::Worker;
                    } else if s.eq_ignore_ascii_case("leader") {
                        cfg.scheduler_role = crate::SchedulerRole::Leader;
                    }
                }
            }
            "fab.local_fallback" | "local_fallback_enabled" => {
                if let Some(b) = v.as_bool() {
                    cfg.local_fallback_enabled = b;
                }
            }
            "fab.local_cpu_weight" | "local_cpu_weight" => {
                if let Some(n) = value_u32(v).filter(|n| *n > 0) {
                    cfg.local_cpu_weight = n;
                }
            }
            "fab.node_quarantine_ms" | "node_quarantine_ms" => {
                if let Some(n) = value_u64(v) {
                    cfg.node_quarantine_ms = n;
                }
            }
            "node.scheduler_reserve_threads" | "scheduler_reserve_threads" => {
                if let Some(n) = value_u32(v) {
                    cfg.scheduler_reserve_threads = n;
                }
            }
            "fab.scheduler_host" | "scheduler_host" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    cfg.scheduler_host = Some(s.to_owned());
                }
            }
            "placement.min_idle_pct" => {
                if let Some(f) = v.as_f64().filter(|f| *f >= 0.0) {
                    cfg.min_measured_idle_pct = f;
                }
            }
            "placement.max_cpu_pressure_some_pct" => {
                if let Some(f) = v.as_f64().filter(|f| *f >= 0.0) {
                    cfg.max_cpu_pressure_some_pct = f;
                }
            }
            "placement.reading_max_age_ms" => {
                if let Some(n) = value_u64(v) {
                    cfg.reading_max_age_ms = n;
                }
            }
            "placement.probe_timeout_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.probe_timeout_ms = n;
                }
            }
            "placement.probe_interval_ms" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.probe_interval_ms = n;
                }
            }
            "node.first_probe_deadline_s" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.first_probe_deadline_ms = n.saturating_mul(1000);
                }
            }
            "placement.admit_overcommit_max" => {
                cfg.admit_overcommit_max = v.as_f64().filter(|f| f.is_finite() && *f >= 1.0)
                    .ok_or_else(|| format!("policy.{k} must be finite and >= 1 (1 admits nothing past capacity)"))?;
            }
            "placement.admit_by_measured" => {
                cfg.admit_by_measured = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false (false: every grant counts whole against claim capacity)"))?;
            }
            "placement.gate_min_cores" => {
                cfg.gate_min_cores = value_u32(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of cores >= 1"))?;
            }
            "placement.rank_by_finish_all" => {
                cfg.rank_by_finish_all = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false (false: only a release follow build ranks by finish)"))?;
            }
            "placement.pack_first" => {
                cfg.pack_first = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false (false: a near-tie goes to the most declared capacity, spreading work)"))?;
            }
            "placement.pack_sleepable_last" => {
                cfg.pack_sleepable_last = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false (false: a near-tie joins the busier node though autosleep could turn it off)"))?;
            }
            "placement.finish_wait_max_s" => {
                cfg.finish_wait_max_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a whole number of seconds (0 never holds)"))?;
            }
            "placement.finish_runs_min" => {
                cfg.finish_runs_min = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?;
            }
            fam if fam.starts_with(crate::FAMILY_PREFER_PREFIX) && fam.ends_with(crate::FAMILY_PREFER_SUFFIX)
                && fam.len() > crate::FAMILY_PREFER_PREFIX.len() + crate::FAMILY_PREFER_SUFFIX.len() => {
                let family = &fam[crate::FAMILY_PREFER_PREFIX.len()..fam.len() - crate::FAMILY_PREFER_SUFFIX.len()];
                let lean = v.as_str().and_then(crate::FamilyLean::parse).ok_or_else(|| format!("policy.{k} must be wide, fast or any"))?;
                cfg.family_prefer.insert(family.to_owned(), lean);
            }
            "placement.admit_idle_floor_pct" => {
                cfg.admit_idle_floor_pct = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
                    .ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100"))?;
            }
            "placement.measured_gate_enabled" => {
                if let Some(b) = v.as_bool() {
                    cfg.measured_gate_enabled = b;
                }
            }
            "fab.local_cgroup_root" | "local_cgroup_root" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    cfg.local_cgroup_root = Some(PathBuf::from(s));
                }
            }
            "fab.local_executor_host" | "local_executor_host" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    cfg.local_executor_host = Some(s.to_owned());
                }
            }
            "room.post_max_bytes" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.room_post_max_bytes = n;
                }
            }
            "room.sender_posts_per_min" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.room_sender_posts_per_min = n;
                }
            }
            "room.room_posts_per_min" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.room_posts_per_min = n;
                }
            }
            "room.backlog_max" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.room_backlog_max = n;
                }
            }
            "room.pull_max" => {
                if let Some(n) = value_u64(v).filter(|n| *n > 0) {
                    cfg.room_pull_max = n;
                }
            }
            // Gen3 admits 0 (final ack closes at once), and refuses anything else that is not a count of seconds.
            "room.final_ack_window_s" => {
                if let Some(n) = value_u64(v) {
                    cfg.room_final_ack_window_s = n;
                }
            }
            "placement.memory_claims" => {
                cfg.memory_policy.memory_claims = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
            }
            "placement.memory_claims_used" => if let Ok(b) = crate::node_runner::validate_memory_claims_used(v) { cfg.memory_policy.memory_claims_used = b; }
            "placement.mem_floor_gb" => if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) { cfg.memory_policy.mem_floor_gb = f; }
            "placement.learned_memory" => {
                cfg.book_policy.learned_memory = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
            }
            "placement.scratch_family_prior" => {
                cfg.book_policy.scratch_family_prior = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
            }
            crate::compiler_use::BASH_COLD_SCOPE => {
                cfg.book_policy.scratch_bash_cold_scoped_prior = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
            }
            crate::compiler_use::BASH_COLD_KINDS => {
                cfg.book_policy.scratch_bash_cold_prior_kinds = crate::compiler_use::parse_bash_cold_kinds(v)?;
            }
            "placement.memory_family_prior" => {
                cfg.book_policy.memory_family_prior = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
            }
            "placement.meter_runs" => {
                let n = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?;
                cfg.book_policy.meter_runs = n;
            }
            "placement.learned_claim_runs" => {
                cfg.book_policy.learned_claim_runs = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?;
            }
            "placement.meter_max_rows" => {
                cfg.book_policy.meter_max_rows = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?;
            }
            "node.compute_memory_percent" => {
                let f = v.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f <= 100.0)
                    .ok_or_else(|| format!("policy.{k} must be a number in (0, 100]"))?;
                cfg.compute_memory_percent = f;
            }
            "placement.job_tmp_min_mb" | "job_tmp_min_mb" => {
                cfg.job_tmp_min_mb = crate::node_runner::validate_job_tmp_min_mb(v).map_err(|e| e.message)?;
            }
            "ci.shell_compiler_use" => if let Some(Ok(m)) = v.as_str().map(crate::compiler_use::ShellCompilerUse::parse) { cfg.shell_compiler_use = m; }
            "ci.compiler_use_default" => if let Some(Ok(m)) = v.as_str().map(crate::compiler_use::CompilerUseDefault::parse) { cfg.compiler_use_default = m; }
            "job.target_slot_max_gb" => if let Some(n) = value_u64(v) { cfg.target_slot_max_gb = n; }
            key if key.starts_with("placement.write_") => {
                crate::write_rate::validate(key, v)?;
                cfg.extra.insert(key.to_owned(), v.clone());
            }
            "placement.disk_claims_written" => { cfg.disk_policy.disk_claims_written = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            "node.gc_fill_pct" => if let Some(n) = value_u64(v) { cfg.disk_policy.gc_fill_pct = n; }
            "node.gc_keep_days" => { cfg.gc_keep_days = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "placement.min_free_gb" => if let Some(n) = value_u64(v) { cfg.disk_policy.min_free_gb = n; cfg.node_min_free_gb = n; }
            "node.expected_disk_gb" | "placement.expected_disk_gb" => {
                cfg.disk_policy.expected_disk_gb = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?;
            }
            "storage.admission_reserve_bytes" => {
                cfg.disk_policy.admission_reserve_bytes = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?;
            }
            "disk.work_path" => { cfg.disk_work_path = v.as_str().ok_or_else(|| format!("policy.{k} must be a string"))?.to_owned(); }
            "disk.work_warn_pct" => { cfg.disk_work_warn_pct = value_u64(v).filter(|n| *n <= 100).ok_or_else(|| format!("policy.{k} must be an integer in 0..=100"))?; }
            "disk.work_refuse_pct" => { cfg.disk_work_refuse_pct = value_u64(v).filter(|n| *n <= 100).ok_or_else(|| format!("policy.{k} must be an integer in 0..=100"))?; }
            "placement.gate_keeps_width" => { cfg.grant_policy.gate_keeps_width = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            "job.grant_release_reserve" => if let Some(b) = v.as_bool() { cfg.grant_policy.grant_release_reserve = b; }
            "job.busy_window_s" => if let Some(n) = value_u64(v).filter(|n| *n >= 1) { cfg.grant_policy.busy_window_s = n; }
            "job.busy_window_fab_s" => if let Some(n) = value_u64(v).filter(|n| *n >= 1) { cfg.grant_policy.busy_window_fab_s = n; }
            "job.grant_release_interval_s" => if let Some(n) = value_u64(v) { cfg.grant_policy.grant_release_interval_s = n; }
            "job.grant_release_margin" => if let Some(f) = v.as_f64().filter(|f| f.is_finite() && (1.0..=4.0).contains(f)) { cfg.grant_policy.grant_release_margin = f; }
            "job.grant_release_floor_cores" => if let Some(n) = value_u32(v).filter(|n| *n >= 1) { cfg.grant_policy.grant_release_floor_cores = n; }
            "job.grant_release_grow_share" => if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f <= 4.0) { cfg.grant_policy.grant_release_grow_share = f; }
            "client.hub_port_place_wait_s" | "hub_port_place_wait_s" => if let Some(n) = value_u64(v) { cfg.grant_policy.hub_port_place_wait_s = n; }
            "client.keep_on_loss" => {
                cfg.client_keep_on_loss = match v {
                    Value::Bool(b) => *b,
                    Value::Number(n) if n.as_u64() == Some(0) => false,
                    Value::Number(n) if n.as_u64() == Some(1) => true,
                    _ => return Err("policy.client.keep_on_loss must be 0 or 1".to_owned()),
                };
            }
            "client.kept_wall_ms" => {
                cfg.client_kept_wall_ms = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| "policy.client.kept_wall_ms must be >= 1".to_owned())?;
            }
            "client.lost_grace_s" => {
                cfg.client_lost_grace_s = value_u64(v).ok_or_else(|| "policy.client.lost_grace_s must be a non-negative integer".to_owned())?;
            }
            "client.keep_kinds" => {
                let arr = v.as_array().ok_or_else(|| "policy.client.keep_kinds must list distinct job class names".to_owned())?;
                let mut seen = std::collections::BTreeSet::new();
                cfg.client_keep_kinds = arr.iter().map(|w| w.as_str().filter(|s| !s.is_empty() && seen.insert(*s)).map(str::to_owned).ok_or_else(|| "policy.client.keep_kinds must list distinct job class names".to_owned())).collect::<Result<Vec<_>, _>>()?;
            }
            "dispatch.max_inflight" => if let Some(n) = value_usize(v).filter(|n| *n > 0) { cfg.dispatch_caps.max_inflight = n; }
            "dispatch.max_inflight_per_project" => if let Some(n) = value_usize(v).filter(|n| *n > 0) { cfg.dispatch_caps.max_inflight_per_project = n; }
            "dispatch.max_inflight_per_caller" => if let Some(n) = value_usize(v).filter(|n| *n > 0) { cfg.dispatch_caps.max_inflight_per_caller = n; }
            "dispatch.launch_workers" => if let Some(n) = value_usize(v).filter(|n| *n > 0) { cfg.dispatch_caps.launch_workers = n; }
            "dispatch.class_first" | "dispatch_class_first" => if let Some(arr) = v.as_array() {
                let mut classes = Vec::with_capacity(arr.len());
                if arr.iter().all(|item| item.as_str().is_some_and(|s| matches!(s, "push-proof" | "gate-authority" | "keeper") && !classes.iter().any(|c: &String| c == s) && { classes.push(s.to_owned()); true })) {
                    cfg.dispatch_class_first = classes;
                }
            }
            "placement.push_proof_key_prefix" | "push_proof_key_prefix" => if let Some(s) = v.as_str() { cfg.push_proof_key_prefix = s.to_owned(); }
            "placement.admit_io_pressure_max_pct" | "admit_io_pressure_max_pct" => if let Some(f) = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f)) { cfg.admit_io_pressure_max_pct = f; cfg.capacity_stall_bar = Some(f); }
            "placement.stall_psi_scope" | "stall_psi_scope" => if let Some(s) = v.as_str().filter(|s| matches!(*s, "fab" | "node")) { cfg.stall_psi_scope = s.to_owned(); }
            "placement.host_io_pressure_max_pct" => { cfg.host_io_pressure_max_pct = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
                .ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100 (0: the host's I/O stall never counts under scope fab)"))?; }
            "node.watch_calls" | "node_watch_calls" => if let Some(b) = v.as_bool() { cfg.node_watch_calls = b; }
            "node.exit_watch" | "node_exit_watch" => if let Some(b) = v.as_bool() { cfg.node_exit_watch = b; }
            "placement.learned_claim_fresh_s" => { cfg.grant_policy.learned_claim_fresh_s = v.as_f64().filter(|f| f.is_finite() && *f >= 1.0).ok_or_else(|| "policy.placement.learned_claim_fresh_s must be at least 1".to_owned())?; }
            // gen3's learned-claim keys, read live by the learned width an elastic seat ask places within (engine
            // learned_width, 12-15; wave 2 B, 12-14, had retired placement.learned_claims and _margin_cores from admission).
            crate::engine::LEARNED_CLAIMS | crate::engine::LEARNED_CLAIM_MARGIN_CORES | crate::engine::LEARNED_CLAIM_PRIOR_RUNS
            | crate::engine::LEARNED_CLAIM_PRIOR_FRESH_S => {
                crate::engine::validate_learned_claim_setting(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // Retired (gen3 policy.py RETIRED, ignored so a site file written before the retirement still starts fabd):
            // gen3's 11-23 retirements placement.admit_by_measured_idle, placement.measured_idle_hosts and
            // placement.busy_from_proc_stat; and the fab placement rebuild's wave 2 B (12-14), whose one admission rule
            // (engine admit_cores) replaced placement.stretch_exact_asks, placement.overcommit_kinds,
            // placement.grant_lent_load and placement.grant_within_load, and counts an elastic job's least where the learned
            // claim (placement.learned_claim_max_factor) counted its use. None lands in `extra`.
            "placement.admit_by_measured_idle" | "placement.measured_idle_hosts" | "placement.busy_from_proc_stat"
            | "placement.stretch_exact_asks" | "placement.overcommit_kinds" | "placement.grant_lent_load" | "placement.grant_within_load"
            | "placement.learned_claim_max_factor" => {}
            // Retired by the fab placement rebuild's wave 2 C+D (12-14, crate::reserves): the gate floor, the p0 hold and its
            // preempt. Reserves lend and land work takes the land reserve first; none of these lands in `extra`.
            k if crate::reserves::retired(k) => {}
            // Retired by the fab placement rebuild's wave 2 E+G (12-14, grant_release::retired): one resize round and one pin
            // patience replaced job.idle_claim_window_s, job.grow_past_placed, placement.exact_p0_yield_after_s and
            // node.pinned_drain_patience_s; none lands in `extra`.
            k if crate::grant_release::retired(k) => {}
            "node.pinned_drain_max_hold_s" if !v.is_u64() => return Err(format!("policy.{k} must be a nonnegative whole number (0: unlimited)")),
            // crate::reserves: every reserve's lend share and yield, the kill switch and the one land floor, judged here and
            // read live from `extra` or a `config.set`.
            k if crate::reserves::validate(k, v).is_some() => {
                crate::reserves::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.reboot_refuse_transient_listeners" => { cfg.reboot_refuse_transient_listeners = v.as_bool().ok_or_else(|| "policy.node.reboot_refuse_transient_listeners must be true or false".to_owned())?; }
            "node.reboot_listeners_back_s" => { cfg.reboot_listeners_back_s = v.as_u64().filter(|n| *n >= 1).ok_or_else(|| "policy.node.reboot_listeners_back_s must be at least 1".to_owned())?; }
            "node.reboot_drop_ok" => {
                let arr = v.as_array().ok_or_else(|| "policy.node.reboot_drop_ok must be a list of non-empty strings".to_owned())?;
                cfg.reboot_drop_ok = arr.iter().map(|w| w.as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| "policy.node.reboot_drop_ok must be a list of non-empty strings".to_owned())).collect::<Result<Vec<_>, _>>()?;
            }
            "job.sandbox" => if let Some(s) = v.as_str().filter(|s| matches!(*s, "none" | "bwrap")) { cfg.job_sandbox = s.to_owned(); }
            "job.sandbox_network" => if let Some(s) = v.as_str().filter(|s| matches!(*s, "shared" | "none")) { cfg.job_sandbox_network = s.to_owned(); }
            "fab.land_reserve" | "land_reserve" => {
                let parsed = parse_reserve_words::<u32>(k, v)?;
                cfg.land_reserve_cores = parsed
                    .get(LAND_RESERVE_WILDCARD_HOST)
                    .copied()
                    .unwrap_or(0);
                cfg.land_reserve = parsed;
            }
            "fab.land_disk_reserve_gb" | "land_disk_reserve_gb" => {
                cfg.land_disk_reserve_gb = parse_reserve_words::<u64>(k, v)?;
            }
            "fab.reserve_priorities" | "reserve_priorities" => {
                cfg.reserve_priorities = parse_reserve_priorities(k, v)?;
            }
            "node.min_free_gb" | "node_min_free_gb" => {
                let n = v
                    .as_u64()
                    .ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?;
                cfg.node_min_free_gb = n;
                cfg.disk_policy.min_free_gb = n;
            }
            "placement.disk_claims" | "disk_claims" => {
                let b = v
                    .as_bool()
                    .ok_or_else(|| format!("policy.{k} must be a boolean"))?;
                cfg.disk_claims = b;
                cfg.disk_policy.disk_claims = b;
            }
            "placement.learned_scratch" | "learned_scratch" => {
                let b = v
                    .as_bool()
                    .ok_or_else(|| format!("policy.{k} must be a boolean"))?;
                cfg.learned_scratch = b;
                cfg.disk_policy.learned_scratch = b;
                cfg.book_policy.learned_scratch = b;
            }
            "job.target_slots_reserve" | "target_slots_reserve" => {
                cfg.target_slots_reserve = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?;
            }
            "job.disk_full_requeue" | "disk_full_requeue" => { cfg.disk_full_requeue = v.as_bool().ok_or_else(|| format!("policy.{k} must be a boolean"))?; }
            "job.restart_requeue" => { cfg.restart_requeue = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            // node_runner reads these from cfg.extra; judged here as gen3 policy.py judges them (the default's type), so a
            // typo refuses instead of failing open to the default.
            "job.cpu_burst" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.weight_by_claim" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // JobEngine::unplaceable_cores reads it live (snap.settings, else cfg.extra).
            crate::engine::REFUSE_UNPLACEABLE => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.io_weight_held" | "job.io_weight_elastic" => {
                v.as_u64().filter(|n| (1..=10_000).contains(n)).ok_or_else(|| format!("policy.{k} must be a whole number 1 to 10000"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "job.cpu_weight_class_factor" => { crate::node_runner::cpu_weight_class_factors(Some(v))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.cpu_quota_percent_per_core" | "job.cpu_weight_per_core" => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // gen3 policy.py: slots and poll at least 1; wait (0: as long as the holders run) and measure (0: no trim) >= 0.
            "job.target_slots_max" | "job.target_slot_poll_ms" => {
                v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // gen3 policy: lists of strings (NAME|IDLE_DAYS|GLOB; a never glob), read by node_gc_classes from cfg.extra.
            "node.gc_classes" | "node.gc_never" => {
                if !v.as_array().is_some_and(|a| a.iter().all(Value::is_string)) { return Err(format!("policy.{k} must be a list of strings")); }
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // engine.rs reads these live (snap.settings, else cfg.extra): judged here so a typo refuses.
            crate::engine::LINK_JOBS_SETTING | crate::engine::LINK_SLOTS_SETTING | crate::engine::LINK_SLOT_WAIT_SETTING | crate::engine::LINK_SLOT_POLL_SETTING => {
                crate::engine::validate_link_setting(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.warm_slot_stamp_mtimes" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "node.browsers_dir" => {
                v.as_str()
                    .filter(|s| crate::node_runner::valid_browsers_dir(s))
                    .ok_or_else(|| format!("policy.{k} must be a plain path (A-Z a-z 0-9 . _ / + : @ -, no '..')"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.gc_docker" | "node.gc_docker_reclaim" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "node.gc_docker_reclaim_image" => {
                v.as_str().filter(|s| crate::node_gc::reclaim_image_ok(s))
                    .ok_or_else(|| format!("policy.{k} must be an image pinned by digest, NAME@sha256:<64 hex> (a bare tag is refused)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.gc_timeout_s" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner reads these from cfg.extra (DEFAULT_LIFELINE_ADOPT_GRACE_S, DEFAULT_LOG_STREAM_POLL_MS).
            "node.lifeline_adopt_grace_s" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner reads these from cfg.extra (DEFAULT_ADOPT_PROBE_RETRIES, DEFAULT_ADOPT_SSH_PER_NODE, DEFAULT_SHIP_TRIES).
            "node.adopt_probe_retries" => { v.as_u64().filter(|n| *n <= 10).ok_or_else(|| format!("policy.{k} must be a whole number from 0 to 10"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "node.adopt_ssh_per_node" | "node.ship_tries" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // engine reads it from cfg.extra (DEFAULT_ATTEMPT_HISTORY_MAX); 0 keeps none.
            // node_runner reads it from cfg.extra (DEFAULT_MAX_ARGV_BYTES): the most bytes a remote job's command may hold.
            "job.max_argv_bytes" | "job.wall_extend_max_min" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // sqlite_store ReceiptBounds reads them from cfg.extra at open.
            crate::sqlite_store::RECEIPTS_KEEP_DAYS | crate::sqlite_store::RECEIPTS_MAX => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0 (0: no bound)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "job.attempt_history_max" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner DOOR_SH reads it from cfg.extra (DEFAULT_RESIZE_MIN_INTERVAL_S): seconds, fractions allowed.
            "job.resize_min_interval_s" => {
                v.as_f64().filter(|s| s.is_finite() && *s > 0.0).ok_or_else(|| format!("policy.{k} must be a number of seconds > 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.log_stream_poll_ms" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::MEASURED_CLAIM | crate::engine::CLAIM_SETTLE | crate::engine::CLAIM_GROWTH | crate::engine::WRAPPED_FAMILY => {
                crate::engine::validate_claim_setting(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::engine::SCRATCH_UNSEEN_FLOOR | crate::engine::SCRATCH_ASK_STANDS => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::SCRATCH_SEED_FILE => { v.as_str().ok_or_else(|| format!("policy.{k} must be a path (\"\" seeds nothing)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "placement.leased_slot_net_of_existing" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "placement.leased_slot_fresh_s" => {
                v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // node_runner SLOT_SWEEP_SH: keep per crate 0 and generations under 2 each turn the release sweep off.
            "job.target_slot_wait_max_s" | "job.target_slot_cap_measure_s" | "node.warm_slot_keep_per_crate" | "node.gc_keep_generations" => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "artifact.error_exit" => {
                crate::parse_artifact_error_exit(v)
                    .ok_or_else(|| format!("policy.{k} must be an exit code in 1..=254"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "dispatch.blocked_wait_rank" => { cfg.dispatch_blocked_wait_rank = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            "dispatch.unplaced_reason_chars" => { cfg.unplaced_reason_chars = value_usize(v).filter(|n| *n >= 80).ok_or_else(|| format!("policy.{k} must be an integer >= 80"))?; }
            "placement.disk_written_fresh_s" => { cfg.disk_written_fresh_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?; }
            "placement.disk_refusal_claims_max" => { cfg.disk_refusal_claims_max = value_usize(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "node.floor_patience_s" => { cfg.node_floor_patience_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "read.waits_window_s" => { cfg.read_waits_window_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?; }
            "read.waits_window_max_s" => { cfg.read_waits_window_max_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?; }
            "operation.max_argv_items" => { cfg.max_argv_items = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; }
            // task/13608: a first source.put of a repo past 256 MiB was refused for good, known tips being excluded only
            // after one lands. gen3 sized it by source.max_bundle_bytes; that name is read alike.
            crate::RAW_STREAM_CAP_KEY | "source.max_bundle_bytes" => {
                cfg.max_raw_stream_bytes = v.as_u64().and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (crate::DEFAULT_MAX_RAW_STREAM_BYTES..=crate::MAX_RAW_STREAM_BYTES_CEILING).contains(n))
                    .ok_or_else(|| format!("policy.{k} ({}) must be a whole number of bytes from {} to {}",
                        crate::RAW_STREAM_CAP_KEY, crate::DEFAULT_MAX_RAW_STREAM_BYTES, crate::MAX_RAW_STREAM_BYTES_CEILING))?;
            }
            "node.hold_expiry_warning_s" => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of seconds (0 disables advance warnings)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "bones.nativereplay.pack_max_bytes" => { cfg.pack_max_bytes = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; }
            "auto_probe_on_serve" => { cfg.auto_probe_on_serve = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            _ => {
                if !crate::placement_health::apply_policy_entry(&mut cfg.placement_health, k, v)?
                    && !crate::gate_calm::apply_policy_entry(&mut cfg.gate_calm, k, v)?
                    && !crate::node_lifecycle::apply_policy_entry(&mut cfg.node_lifecycle, k, v)?
                {
                    cfg.extra.insert(k.to_owned(), v.clone());
                }
            }
    }
    Ok(())
}

/// Overlay a JSON object containing Gen3 `fabd/defaults.json` `"service"` keys and/or
/// flat `FabConfig` keys onto `cfg`. Unknown keys are preserved in `cfg.extra`; invalid
/// values for recognized reserve/placement keys are rejected without mutating `cfg`.
pub fn apply_policy_map(cfg: &mut FabConfig, map: &Map<String, Value>) {
    if !map.is_empty() && !map.contains_key("placement.admit_io_pressure_max_pct") && !map.contains_key("admit_io_pressure_max_pct") { cfg.capacity_stall_bar = None; }
    for (k, v) in map {
        let _ = apply_policy_entry(cfg, k, v);
    }
}

fn apply_policy_map_checked(cfg: &mut FabConfig, map: &Map<String, Value>) -> Result<(), String> {
    let mut staged = cfg.clone();
    for (k, v) in map {
        apply_policy_entry(&mut staged, k, v)?;
    }
    *cfg = staged;
    Ok(())
}

pub(crate) fn apply_settings_doc(cfg: &mut FabConfig, doc: &Value) -> Result<(), String> {
    let Some(obj) = doc.as_object() else {
        return Ok(());
    };
    if let Some(name) = obj
        .get("domain_name")
        .or_else(|| obj.get("domain_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        cfg.domain_id = name.to_owned();
    }
    if let Some(service) = obj.get("service").and_then(Value::as_object) {
        apply_policy_map_checked(cfg, service)?;
    }
    if let Some(policy) = obj.get("policy").and_then(Value::as_object) {
        apply_policy_map_checked(cfg, policy)?;
    }
    apply_policy_map_checked(cfg, obj)?;
    Ok(())
}

/// Load `FabConfig` for `state_root` from `<state_root>/fabd.json` plus optional `--settings`
/// and `--socket` overrides. Defaults socket path to `<state_root>/run/fabd.sock` (Gen3 layout).
pub fn load_fab_config(
    state_root: &Path,
    socket_override: Option<&Path>,
    settings_override: Option<&Path>,
) -> Result<FabConfig, String> {
    let mut cfg = FabConfig::for_dir(state_root);
    cfg.socket_path = socket_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_root.join(GEN3_SOCKET_REL));
    let fabd_json = state_root.join(DEFAULT_CONFIG_FILE_NAME);
    match fleetd_infra::fs::read_regular(&fabd_json) {
        Ok(raw) => {
            let doc: Value = fleetd_infra::json::decode(&raw)
                .map_err(|e| format!("fabd: parse {}: {e}", fabd_json.display()))?;
            apply_settings_doc(&mut cfg, &doc)
                .map_err(|e| format!("fabd: {}: {e}", fabd_json.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("fabd: read {}: {e}", fabd_json.display())),
    }
    if let Some(settings_path) = settings_override {
        let raw = fleetd_infra::fs::read_regular(settings_path)
            .map_err(|e| format!("fabd: read {}: {e}", settings_path.display()))?;
        let doc: Value = fleetd_infra::json::decode(&raw)
            .map_err(|e| format!("fabd: parse {}: {e}", settings_path.display()))?;
        apply_settings_doc(&mut cfg, &doc)
            .map_err(|e| format!("fabd: {}: {e}", settings_path.display()))?;
    }
    if cfg.socket_path.as_os_str().is_empty() {
        cfg.socket_path = state_root.join(DEFAULT_SOCKET_FILE_NAME);
    }
    Ok(cfg)
}

fn resolve_state_root(flag: Option<&str>) -> Result<PathBuf, String> {
    let raw = flag
        .map(str::to_owned)
        .or_else(|| std::env::var("FABD_STATE_ROOT").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "fabd: REFUSED: no state root bound (--state-root or FABD_STATE_ROOT); there is no default"
                .to_owned()
        })?;
    let path = PathBuf::from(raw);
    let abs = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|e| format!("fabd: cwd: {e}"))?
            .join(path)
    };
    refuse_production_binding(&abs, "state root")?;
    Ok(abs)
}

fn cmd_init(
    root: &Path,
    socket_override: Option<&Path>,
    name: &str,
    if_absent: bool,
    gateway_port: Option<u16>,
    gateway_bind: &str,
) -> Result<Value, String> {
    let config_path = root.join(DEFAULT_CONFIG_FILE_NAME);
    if if_absent && config_path.exists() {
        return Ok(json!({
            "domain_id": name,
            "state_root": root.display().to_string(),
            "socket": socket_override
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| root.join(GEN3_SOCKET_REL))
                .display()
                .to_string(),
            "existing": true,
        }));
    }
    let sock_path = socket_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.join(GEN3_SOCKET_REL));

    std::fs::create_dir_all(root).map_err(|e| format!("fabd: mkdir {}: {e}", root.display()))?;
    crate::sqlite_store::SqliteStore::initialize(root, name).map_err(|e| format!("fabd: init: {e}"))?;
    let mut conf = json!({
        "schema": 2,
        "domain_name": name,
        "executors": { "local": { "driver": "local-process" } },
        "default_executor": "local",
        "policy": {}
    });
    if let Some(port) = gateway_port {
        conf["gateway"] = json!({ "port": port, "bind": gateway_bind });
    }
    let encoded = serde_json::to_vec_pretty(&conf)
        .map_err(|e| format!("fabd: encode {}: {e}", config_path.display()))?;
    fleetd_infra::fs::replace_atomic(
        &config_path,
        &encoded,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .map_err(|e| format!("fabd: write {}: {e}", config_path.display()))?;

    let cfg = load_fab_config(root, Some(&sock_path), None)?;
    let svc = FabService::open(cfg).map_err(|e| format!("fabd: init: {e}"))?;
    ensure_local_node(&svc)?;
    let raw_token = random_bytes::<32>().map_err(|e| format!("fabd: random token: {e}"))?;
    let token = hex_encode(&raw_token);
    let admin = domain_admin_name(&svc)?;
    svc.dispatch(
        &admin,
        "admin.token.add",
        json!({ "principal": admin, "token": token }),
    )
    .map_err(|e| format!("fabd: enroll admin token: {e}"))?;

    let cred_dir = root.join("credentials");
    if !cred_dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cred_dir)
            .map_err(|e| format!("fabd: mkdir {}: {e}", cred_dir.display()))?;
    }
    let token_path = cred_dir.join("domain-admin.token");
    let mut token_opts = std::fs::OpenOptions::new();
    token_opts.write(true).create_new(true).mode(0o600);
    let mut fh = fleetd_infra::fs::open_no_follow(&token_path, &mut token_opts, false)
        .map_err(|e| format!("fabd: write {}: {e}", token_path.display()))?;
    writeln!(fh, "{token}").map_err(|e| format!("fabd: write {}: {e}", token_path.display()))?;

    Ok(json!({
        "domain_id": svc.config().domain_id,
        "state_root": root.display().to_string(),
        "admin_token_file": token_path.display().to_string(),
        "socket": sock_path.display().to_string(),
    }))
}

fn toml_value_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(dt) => Value::String(dt.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(toml_value_to_json).collect()),
        toml::Value::Table(t) => Value::Object(
            t.iter().map(|(k, val)| (k.clone(), toml_value_to_json(val))).collect(),
        ),
    }
}

fn extract_ssh_config_from_executors(cfg: &FabConfig) -> Option<PathBuf> {
    let execs = cfg.extra.get("executors")?.as_object()?;
    for ex in execs.values() {
        if ex.get("driver").and_then(Value::as_str) != Some("node-runner") {
            continue;
        }
        let Some(arr) = ex.get("ssh").and_then(Value::as_array) else {
            continue;
        };
        let mut iter = arr.iter().filter_map(Value::as_str);
        while let Some(tok) = iter.next() {
            if tok == "-F" {
                if let Some(p) = iter.next().filter(|s| !s.is_empty()) {
                    return Some(PathBuf::from(p));
                }
            } else if let Some(rest) = tok.strip_prefix("-F").filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(rest));
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct InventoryNodeSpec {
    host: String,
    executor: String,
    node_root: Option<String>,
    total_cores: u32,
    catalog_speed_milli: Option<u32>,
    ram_gb: Option<u64>,
    disk_free_gb: Option<u64>,
    tmp_tmpfs_mb: Option<u64>,
    reserve_ram_gb: Option<f64>,
    /// gen3 inventory `reserve.threads`: threads the node keeps for itself, never claimed (gen3 executors.py `_claim_capacity`).
    reserve_threads: Option<u32>,
    hot_dir: Option<String>,
    capabilities: Option<Value>,
}

fn load_inventory_nodes(
    root: &Path,
    cfg: &FabConfig,
    nodes_file_override: Option<&Path>,
) -> Result<Vec<InventoryNodeSpec>, String> {
    let mut sources: Vec<(String, PathBuf, Option<String>, BTreeSet<String>)> = Vec::new();
    if let Some(execs) = cfg.extra.get("executors").and_then(Value::as_object) {
        for (exec_id, ex) in execs {
            if ex.get("driver").and_then(Value::as_str) != Some("node-runner") {
                continue;
            }
            let nf = nodes_file_override
                .map(Path::to_path_buf)
                .or_else(|| {
                    ex.get("nodes_file")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| {
                            let p = PathBuf::from(s);
                            if p.is_absolute() { p } else { root.join(p) }
                        })
                });
            let Some(nodes_path) = nf else { continue };
            let node_root = ex
                .get("node_root")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let excluded: BTreeSet<String> = ex
                .get("exclude_hosts")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            sources.push((exec_id.clone(), nodes_path, node_root, excluded));
        }
    }
    if sources.is_empty() {
        if let Some(nf) = nodes_file_override {
            let p = if nf.is_absolute() { nf.to_path_buf() } else { root.join(nf) };
            sources.push(("fab-nodes".to_owned(), p, None, BTreeSet::new()));
        }
    }

    let mut by_host: BTreeMap<String, InventoryNodeSpec> = BTreeMap::new();
    for (exec_id, nodes_path, node_root, excluded) in sources {
        let raw = fleetd_infra::fs::read_regular(&nodes_path)
            .map_err(|e| format!("fabd: read node inventory {}: {e}", nodes_path.display()))?;
        let text = String::from_utf8(raw)
            .map_err(|e| format!("fabd: decode node inventory {}: {e}", nodes_path.display()))?;
        let doc: toml::Table = toml::from_str(&text)
            .map_err(|e| format!("fabd: parse node inventory {}: {e}", nodes_path.display()))?;
        let Some(rows) = doc.get("node").and_then(toml::Value::as_array) else {
            continue;
        };
        for row in rows.iter().filter_map(toml::Value::as_table) {
            if row.get("status").and_then(toml::Value::as_str) == Some("decommissioned") {
                continue;
            }
            let Some(host) = row.get("host").and_then(toml::Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if excluded.contains(host) {
                continue;
            }
            let caps = row.get("capabilities").and_then(toml::Value::as_table);
            let reserve = row.get("reserve").and_then(toml::Value::as_table);
            let threads = caps
                .and_then(|c| c.get("threads").or_else(|| c.get("cores")))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .unwrap_or(1);
            let catalog_speed_milli = caps
                .and_then(|c| c.get("core_speed"))
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| (f * 1000.0).round().max(1.0) as u32);
            let ram_gb = caps
                .and_then(|c| c.get("ram_gb"))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok());
            let disk_free_gb = caps
                .and_then(|c| c.get("disk_free_gb"))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok());
            let tmp_tmpfs_mb = caps
                .and_then(|c| c.get("tmp_tmpfs_mb"))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok());
            let reserve_ram_gb = reserve
                .and_then(|r| r.get("ram_gb"))
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .filter(|f| f.is_finite() && *f >= 0.0);
            let reserve_threads = reserve
                .and_then(|r| r.get("threads"))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u32::try_from(n).ok());
            let hot_dir = caps
                .and_then(|c| c.get("hot_root"))
                .and_then(toml::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let capabilities = caps.map(|c| toml_value_to_json(&toml::Value::Table(c.clone())));
            by_host.entry(host.to_owned()).or_insert(InventoryNodeSpec {
                host: host.to_owned(),
                executor: exec_id.clone(),
                node_root: node_root.clone(),
                total_cores: threads,
                catalog_speed_milli,
                ram_gb,
                disk_free_gb,
                tmp_tmpfs_mb,
                reserve_ram_gb,
                reserve_threads,
                hot_dir,
                capabilities,
            });
        }
    }
    Ok(by_host.into_values().collect())
}

pub fn ensure_inventory_nodes(
    root: &Path,
    svc: &FabService,
    nodes_file_override: Option<&Path>,
) -> Result<(), String> {
    let specs = load_inventory_nodes(root, svc.config(), nodes_file_override)?;
    if specs.is_empty() {
        return Ok(());
    }
    let existing: BTreeSet<String> = svc
        .store()
        .lock()
        .map_err(|_| "fabd: store lock poisoned".to_owned())?
        .snapshot()
        .nodes
        .keys()
        .cloned()
        .collect();
    let admin = domain_admin_name(svc)?;
    // gen3's nodes rows carry no cores, speed or RAM (its inventory does, read each time: executors.NodeRunner.inventory()),
    // so a node they hold reads 0 cores and is never placed: the inventory fills in what its record lacks.
    {
        let store = svc.store();
        let mut guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
        let mut changed = false;
        for spec in specs.iter().filter(|s| existing.contains(&s.host)) {
            if let Some(node) = guard.snapshot_mut().nodes.get_mut(&spec.host) {
                changed |= fill_from_inventory(node, spec);
            }
        }
        if changed {
            guard.commit().map_err(|e| format!("fabd: record the node inventory: {e}"))?;
        }
    }
    for spec in specs {
        if existing.contains(&spec.host) {
            continue;
        }
        let mut req = json!({
            "host": spec.host,
            "total_cores": spec.total_cores,
            "executor": spec.executor,
        });
        if let Some(m) = req.as_object_mut() {
            if let Some(spd) = spec.catalog_speed_milli {
                m.insert("catalog_speed_milli".into(), json!(spd));
            }
            if let Some(gb) = spec.ram_gb {
                m.insert("ram_gb".into(), json!(gb));
            }
            if let Some(gb) = spec.disk_free_gb {
                m.insert("disk_total_bytes".into(), json!(gb.saturating_mul(crate::BYTES_PER_GIB)));
            }
            if let Some(mb) = spec.tmp_tmpfs_mb {
                m.insert("tmp_tmpfs_mb".into(), json!(mb));
            }
            if let Some(r) = spec.reserve_ram_gb {
                m.insert("reserve_ram_gb".into(), json!(r));
            }
            if let Some(t) = spec.reserve_threads {
                m.insert("reserve_threads".into(), json!(t));
            }
            if let Some(nr) = spec.node_root {
                m.insert("node_root".into(), json!(nr));
            }
            if let Some(hd) = spec.hot_dir {
                m.insert("hot_dir".into(), json!(hd));
            }
            if let Some(caps) = spec.capabilities {
                m.insert("capabilities".into(), caps);
            }
        }
        svc.dispatch(&admin, "node.register", req)
            .map_err(|e| format!("fabd: register inventory node '{}': {e}", spec.host))?;
    }
    Ok(())
}

/// The inventory's facts for a node whose record lacks them (cores, speed, RAM, disk, tmpfs, its node paths and
/// capabilities); a fact the record already has stays. True when any changed.
fn fill_from_inventory(node: &mut crate::store::NodeRecord, spec: &InventoryNodeSpec) -> bool {
    let before = node.clone();
    if node.total_cores == 0 {
        node.total_cores = spec.total_cores;
    }
    if node.catalog_speed_milli.is_none() {
        node.catalog_speed_milli = spec.catalog_speed_milli;
    }
    if node.memory_total_bytes == 0 {
        node.memory_total_bytes = spec.ram_gb.map_or(0, |gb| gb.saturating_mul(crate::BYTES_PER_GIB));
    }
    if node.disk_total_bytes == 0 {
        node.disk_total_bytes = spec.disk_free_gb.map_or(0, |gb| gb.saturating_mul(crate::BYTES_PER_GIB));
    }
    if node.tmp_tmpfs_mb.is_none() {
        node.tmp_tmpfs_mb = spec.tmp_tmpfs_mb;
    }
    let facts = [
        ("reserve_ram_gb", spec.reserve_ram_gb.map(|r| json!(r))),
        ("node_root", spec.node_root.clone().map(Value::String)),
        ("hot_dir", spec.hot_dir.clone().map(Value::String)),
        ("capabilities", spec.capabilities.clone()),
    ];
    for (key, value) in facts {
        if let Some(value) = value {
            node.extra.entry(key.to_owned()).or_insert(value);
        }
    }
    // The reserve is the inventory's to say, read each load as gen3 read it each placement: an edit to it (a household
    // hold, a serving reserve) reaches the live record, and a reserve the inventory drops is gone.
    match spec.reserve_threads {
        Some(t) => { node.extra.insert("reserve_threads".to_owned(), json!(t)); }
        None => { node.extra.remove("reserve_threads"); }
    }
    *node != before
}

/// The domain admin fabd acts as for its own registrations: one the fab database names (gen3's domain_admins; the live
/// one's are prn_ ids, 12-07), never a hardcoded "root".
fn domain_admin_name(svc: &FabService) -> Result<String, String> {
    svc.store().lock().map_err(|_| "fabd: store lock poisoned".to_owned())?
        .snapshot().principals.values().find(|p| p.active && p.domain_admin).map(|p| p.name.clone())
        .ok_or_else(|| "fabd: REFUSED: the fab database names no domain admin for fabd to act as".to_owned())
}

fn cmd_check(
    root: &Path,
    socket_override: Option<&Path>,
    settings_override: Option<&Path>,
    node_ssh_config_override: Option<&Path>,
    nodes_file_override: Option<&Path>,
) -> Result<Value, String> {
    if !std::fs::metadata(root).map_err(|e| format!("fabd: check: state root {}: {e}", root.display()))?.is_dir() {
        return Err(format!("fabd: check: state root {} is not a directory", root.display()));
    }
    std::fs::read_dir(root).map_err(|e| format!("fabd: check: read_dir {}: {e}", root.display()))?;
    let config_path = root.join(DEFAULT_CONFIG_FILE_NAME);
    if !std::fs::metadata(&config_path).map_err(|e| format!("fabd: check: config {}: {e}", config_path.display()))?.is_file() {
        return Err(format!("fabd: check: config {} is not a regular file", config_path.display()));
    }
    let cfg = load_fab_config(root, socket_override, settings_override)?;
    let bridge_sock = cfg.socket_path.parent().unwrap_or(root).join("bridge.sock");
    let gw_cfg = crate::door_bridge::GatewayConfig::from_fab_config(&cfg, bridge_sock.clone())
        .map_err(|e| format!("fabd: check: gateway: {e}"))?;
    let inv_nodes = load_inventory_nodes(root, &cfg, nodes_file_override)?;
    let inv_names: Vec<String> = inv_nodes.iter().map(|n| n.host.clone()).collect();
    let eff_ssh_cfg = node_ssh_config_override
        .map(Path::to_path_buf)
        .or_else(|| extract_ssh_config_from_executors(&cfg));
    if let Some(parent) = cfg.socket_path.parent().filter(|p| p.exists()) {
        if !parent.is_dir() { return Err(format!("fabd: check: socket dir {} is not a directory", parent.display())); }
        std::fs::read_dir(parent).map_err(|e| format!("fabd: check: read_dir {}: {e}", parent.display()))?;
    }
    let lock_path = root.join(DEFAULT_LOCK_FILE_NAME);
    let (lock_exists, lock_held) = match fleetd_infra::fs::LockGuard::try_existing(&lock_path) {
        Ok(guard) => { drop(guard); (true, false) }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, false),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (true, true),
        Err(e) => return Err(format!("fabd: check: lock {}: {e}", lock_path.display())),
    };
    let (state_path, sqlite_path, token_path) = (root.join(DEFAULT_STATE_FILE_NAME), root.join("fabd.sqlite3"), root.join("credentials").join("domain-admin.token"));
    let (state_json_present, sqlite_present, admin_token_present) = (state_path.exists(), sqlite_path.exists(), token_path.exists());
    if state_json_present {
        let raw = fleetd_infra::fs::read_regular(&state_path).map_err(|e| format!("fabd: check: read {}: {e}", state_path.display()))?;
        let _: crate::store::StoreSnapshot = serde_json::from_slice(&raw).map_err(|e| format!("fabd: check: parse {}: {e}", state_path.display()))?;
    }
    // The domain gen5 serves is gen3's own, in place (sqlite_store.rs): its authority row is read as `open` reads it.
    let gen3_domain = if sqlite_present {
        let _ = fleetd_infra::fs::open_no_follow(&sqlite_path, std::fs::OpenOptions::new().read(true), true)
            .map_err(|e| format!("fabd: check: open {}: {e}", sqlite_path.display()))?;
        Some(crate::sqlite_store::check_domain(root).map_err(|e| format!("fabd: check: {e}"))?)
    } else {
        None
    };
    if admin_token_present {
        let _ = fleetd_infra::fs::read_regular(&token_path).map_err(|e| format!("fabd: check: read {}: {e}", token_path.display()))?;
    }
    Ok(json!({
        "ok": true, "domain_id": cfg.domain_id, "state_root": root.display().to_string(),
        "socket": cfg.socket_path.display().to_string(), "socket_exists": cfg.socket_path.exists(),
        "bridge_socket": bridge_sock.display().to_string(), "gateway_configured": gw_cfg.is_some(),
        "inventory_nodes": inv_names,
        "node_ssh_config": eff_ssh_cfg.map(|p| p.display().to_string()),
        "config_path": config_path.display().to_string(), "lock_path": lock_path.display().to_string(),
        "lock_exists": lock_exists, "lock_held": lock_held, "state_json_present": state_json_present,
        "sqlite_present": sqlite_present, "admin_token_present": admin_token_present, "gen3_domain": gen3_domain,
    }))
}

/// A Unix socket some process accepts on now (a connect succeeds), never merely a file at the path.
fn listening(sock: &Path) -> bool {
    fleetd_infra::accept::connect(sock).is_ok()
}

fn cmd_serve(
    root: &Path,
    socket_override: Option<&Path>,
    settings_override: Option<&Path>,
    node_ssh_config: Option<PathBuf>,
    nodes_file_override: Option<PathBuf>,
) -> Result<(), String> {
    let mut signals = ControlSignals::block_before_threads()
        .map_err(|e| format!("fabd: signals: {e}"))?;
    let mut cfg = load_fab_config(root, socket_override, settings_override)?;
    cfg.node_ssh_config = node_ssh_config.or_else(|| extract_ssh_config_from_executors(&cfg));
    if cfg.local_executor_host.is_none() {
        let only_local = cfg
            .extra
            .get("executors")
            .and_then(Value::as_object)
            .map(|m| m.len() == 1 && m.contains_key("local"))
            .unwrap_or(false);
        if only_local {
            cfg.local_executor_host = Some("local".to_owned());
        }
    }
    let sock_path = cfg.socket_path.clone();
    let bridge_sock = sock_path.parent().unwrap_or(root).join("bridge.sock");
    let gw_cfg = crate::door_bridge::GatewayConfig::from_fab_config(&cfg, bridge_sock.clone())
        .map_err(|e| format!("fabd: gateway: {e}"))?;
    // Validate inventory.toml fail-closed before binding sockets or spawning threads.
    let _ = load_inventory_nodes(root, &cfg, nodes_file_override.as_deref())?;

    let domain_id = cfg.domain_id.clone();
    let svc = Arc::new(FabService::open(cfg).map_err(|e| format!("fabd: start: {e}"))?);
    ensure_local_node(&svc)?;
    ensure_inventory_nodes(root, &svc, nodes_file_override.as_deref())?;
    let epoch = svc.writer_epoch().map_err(|e| format!("fabd: epoch: {e}"))?;

    let gateway_daemon = if let Some(gcfg) = gw_cfg {
        let gw = Arc::new(crate::door_bridge::GatewayDaemon::new(gcfg));
        gw.prepare().map_err(|e| format!("fabd: gateway prepare: {e}"))?;
        svc.attach_gateway(Arc::clone(&gw));
        svc.sync_gateway_keys()
            .map_err(|e| format!("fabd: gateway keys: {e}"))?;
        Some(gw)
    } else {
        None
    };

    let bridge_handle = if gateway_daemon.is_some() {
        let accepting_bridge = Arc::clone(&svc);
        let bsock = bridge_sock.clone();
        Some(
            std::thread::Builder::new()
                .name("fabd-accept-bridge".into())
                .spawn(move || accepting_bridge.serve_bridge(&bsock))
                .map_err(|e| format!("fabd: spawn bridge accept thread: {e}"))?,
        )
    } else {
        None
    };

    let accepting = Arc::clone(&svc);
    let accept_sock = sock_path.clone();
    let handle = std::thread::Builder::new()
        .name("fabd-accept".into())
        .spawn(move || accepting.serve_unix(Some(&accept_sock)))
        .map_err(|e| format!("fabd: spawn accept thread: {e}"))?;

    // The readiness ceiling is the crate's `DEFAULT_STARTUP_WAIT_MS`, which a test that watches for the banner
    // reads too, so both sides wait the same number rather than a literal that a loaded node outruns.
    let deadline = Instant::now() + BIND_WAIT;
    // Ready means our own listener answers: a crashed daemon's socket file exists before ours is bound.
    while (!listening(&sock_path) || (gateway_daemon.is_some() && !listening(&bridge_sock)))
        && !handle.is_finished()
        && !bridge_handle.as_ref().is_some_and(|h| h.is_finished())
        && Instant::now() < deadline
    {
        std::thread::sleep(BIND_POLL);
    }
    if handle.is_finished() {
        svc.begin_drain();
        if let Some(bh) = bridge_handle {
            let _ = bh.join();
        }
        let joined = handle
            .join()
            .map_err(|_| "fabd: accept thread panicked".to_owned())?;
        return joined.map_err(|e| format!("fabd: serve: {e}"));
    }
    if let Some(bh) = bridge_handle.as_ref() {
        if bh.is_finished() {
            svc.begin_drain();
            let _ = handle.join();
            let bh = bridge_handle.unwrap();
            let joined = bh
                .join()
                .map_err(|_| "fabd: bridge accept thread panicked".to_owned())?;
            return joined.map_err(|e| format!("fabd: bridge serve: {e}"));
        }
    }
    // The loop spent the whole startup budget; a socket still unbound is refused, not announced over a banner.
    if !sock_path.exists() {
        svc.begin_drain();
        let _ = handle.join();
        if let Some(bh) = bridge_handle {
            let _ = bh.join();
        }
        return Err(format!("fabd: REFUSED: {} not bound within {} ms (DEFAULT_STARTUP_WAIT_MS)", sock_path.display(), BIND_WAIT.as_millis()));
    }
    if gateway_daemon.is_some() && !bridge_sock.exists() {
        svc.begin_drain();
        let _ = handle.join();
        if let Some(bh) = bridge_handle {
            let _ = bh.join();
        }
        return Err(format!("fabd: REFUSED: {} not bound within {} ms (DEFAULT_STARTUP_WAIT_MS)", bridge_sock.display(), BIND_WAIT.as_millis()));
    }

    if let Some(ref gw) = gateway_daemon {
        if let Err(e) = gw.start() {
            svc.begin_drain();
            let _ = handle.join();
            if let Some(bh) = bridge_handle {
                let _ = bh.join();
            }
            return Err(format!("fabd: gateway start: {e}"));
        }
    }

    println!(
        "fabd: domain {domain_id} epoch {epoch} on {}",
        sock_path.display()
    );
    let _ = std::io::stdout().flush();

    if let Err(e) = signals.wait() {
        eprintln!("fabd: signals: {e}; draining");
    }
    svc.begin_drain();
    let joined = handle
        .join()
        .map_err(|_| "fabd: accept thread panicked during drain".to_owned())?;
    let bridge_joined = match bridge_handle {
        Some(bh) => bh
            .join()
            .map_err(|_| "fabd: bridge accept thread panicked during drain".to_owned())?,
        None => Ok(()),
    };
    svc.stop_gateway();
    let _ = std::io::stdout().flush();
    joined.map_err(|e| format!("fabd: serve: {e}"))?;
    bridge_joined.map_err(|e| format!("fabd: bridge serve: {e}"))
}

/// Whether `cfg` makes `"local"` the active default executor (`fabd/service.py:67-87`):
/// `executors` must contain `"local"`, and either `default_executor` is `"local"`, or
/// `default_executor` is unset/empty and `"local"` is the sole configured executor.
/// When `default_executor` names a remote executor (e.g. `"fab-nodes"`) or non-local
/// executors exist without `"local"` explicitly chosen as default, `ensure_local_node`
/// must neither register `"local"` nor overwrite a migrated gen3 `local` row's `total_cores = 0`.
pub(crate) fn default_executor_is_local(cfg: &FabConfig) -> bool {
    let Some(execs) = cfg.extra.get("executors").and_then(Value::as_object) else {
        return false;
    };
    if !execs.contains_key("local") {
        return false;
    }
    match cfg
        .extra
        .get("default_executor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(default) => default == "local",
        None => execs.len() == 1,
    }
}

/// Path to this Linux host's kernel boot UUID (`fabd/executors.py` `LocalProcess.boot_id`).
const KERNEL_BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Read this host's current kernel boot UUID (`/proc/sys/kernel/random/boot_id`), trimmed.
/// Returns `None` if unreadable or empty (e.g. restricted `/proc`).
pub(crate) fn read_local_boot_id() -> Option<String> {
    let (bytes, _) =
        fleetd_infra::fs::read_no_follow(Path::new(KERNEL_BOOT_ID_PATH), 256, false).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Register the default `local` executor node when `fabd.json` makes `local` the active default
/// executor (`fabd/service.py` default_config) and no `local` node is registered yet, and refresh
/// `boot_id` from `/proc/sys/kernel/random/boot_id` on any existing `local` node row so
/// `fab nodes --json` always reports the host's live kernel boot id (`fabd/executors.py`).
pub fn ensure_local_node(svc: &FabService) -> Result<(), String> {
    let local_boot = read_local_boot_id();
    let cores = default_executor_is_local(svc.config()).then(|| {
        let min_cores = svc.config().land_reserve_cores_for("local").saturating_add(2);
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4)
            .max(min_cores)
    });
    {
        // A local node gen3's rows already hold carries no cores (gen3 keeps none there) and may
        // carry an empty or pre-reboot boot_id: backfill cores only when `local` is the default
        // executor, and always refresh boot_id from the host's live kernel boot UUID.
        let store = svc.store();
        let mut guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
        let (mut found_local_host, mut changed) = (false, false);
        for node in guard.snapshot_mut().nodes.values_mut() {
            if node.host != "local" && node.executor.as_deref() != Some("local") {
                continue;
            }
            if node.host == "local" {
                found_local_host = true;
                if let Some(c) = cores.filter(|_| node.total_cores == 0) {
                    node.total_cores = c;
                    changed = true;
                }
            }
            if let Some(boot) = local_boot
                .as_deref()
                .filter(|b| node.extra.get("boot_id").and_then(Value::as_str) != Some(*b))
            {
                node.extra.insert("boot_id".to_owned(), json!(boot));
                changed = true;
            }
        }
        if changed {
            guard.commit().map_err(|e| format!("fabd: record the local node: {e}"))?;
        }
        if found_local_host {
            return Ok(());
        }
    }
    let Some(cores) = cores else {
        return Ok(());
    };
    // gen3's database names no principal "root" (the live one's domain admins are prn_ ids, 12-07): the node registers as
    // a domain admin the database has, the domain_admins row gen3's own _admin check reads.
    let admin = domain_admin_name(svc)?;
    let mut req = json!({ "host": "local", "total_cores": cores, "status": "online", "executor": "local" });
    if let Some(boot) = local_boot {
        req["boot_id"] = json!(boot);
    }
    svc.dispatch(&admin, "node.register", req)
        .map_err(|e| format!("fabd: register local node: {e}"))?;
    Ok(())
}

/// Parse CLI arguments and run `fabd`. Returns the process exit status.
pub fn run_argv(argv: &[String]) -> i32 {
    if argv.first().map(String::as_str) == Some(crate::door_bridge::DOOR_BRIDGE_FLAG) {
        if argv.len() == 3 {
            return crate::door_bridge::run_door_bridge(Path::new(&argv[1]), &argv[2]);
        }
        eprintln!("usage: fabd {} <socket> <key_id>", crate::door_bridge::DOOR_BRIDGE_FLAG);
        return 2;
    }
    match argv.first().map(String::as_str) {
        Some("admin") => return crate::client_cli::cmd_admin(&argv[1..]),
        Some("client-init") => return crate::client_cli::cmd_client_init(&argv[1..]),
        Some("follow") => return crate::client_cli::cmd_follow(&argv[1..]),
        Some("gc-classes") => return crate::node_gc_classes::cmd(&argv[1..]),
        Some("fold-modules") => {
            let folded = crate::client_cli::fold_modules_with_policy(&argv[1..], &FabConfig::default());
            println!("{}", folded.join(" "));
            return 0;
        }
        Some("mirror") => {
            let cfg = match crate::mirror::MirrorConfig::from_env_or(&FabConfig::default().data_dir) {
                Ok(c) => c,
                Err(e) => { eprintln!("fab mirror: {e}"); return 1; }
            };
            let rest = &argv[1..];
            let (rc, lines) = crate::mirror::cmd_mirror(&cfg, rest, None, None);
            let as_json = rc != 2 && rest.first().map(String::as_str) == Some("ensure") && rest.iter().any(|a| a == "--json");
            for l in lines {
                if rc != 0 && !as_json { eprintln!("{l}"); } else { println!("{l}"); }
            }
            return rc;
        }
        Some("watch") => return match argv.get(1) {
            Some(dir) => match crate::node_runner::run_watch_stdio(Path::new(dir)) {
                Ok(()) => 0,
                Err(e) => { eprintln!("fabd watch: {e}"); 1 }
            },
            None => { eprintln!("usage: fabd watch <logs_dir>"); 2 }
        },
        _ => {}
    }
    let parsed = match parse(GRAMMAR, argv) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fabd: {e}\n{USAGE}");
            return 2;
        }
    };
    if parsed.effective("--help").next().is_some() {
        println!("{USAGE}");
        return 0;
    }
    let check_flag = parsed.effective("--check").next().is_some();
    if parsed.remaining.len() > 1 {
        eprintln!(
            "fabd: unexpected argument '{}'\n{USAGE}",
            parsed.remaining[1].text
        );
        return 2;
    }
    let verb = match parsed.remaining.first().map(|t| t.text.as_str()) {
        Some(v) => v,
        None if check_flag => "check",
        None => {
            eprintln!("fabd: missing subcommand (expected 'init', 'serve', or 'check')\n{USAGE}");
            return 2;
        }
    };
    let state_flag = parsed
        .effective("--state-root")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| t.text.as_str());
    let root = match resolve_state_root(state_flag) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let sock_override = parsed
        .effective("--socket")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| PathBuf::from(&t.text));
    let settings_override = parsed
        .effective("--settings")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| PathBuf::from(&t.text));

    let node_ssh_config_opt = parsed
        .effective("--node-ssh-config")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| PathBuf::from(&t.text));
    let nodes_file_opt = parsed
        .effective("--nodes-file")
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| PathBuf::from(&t.text));

    let verb = if check_flag && verb == "serve" { "check" } else { verb };
    match verb {
        "check-schema" => match crate::sqlite_store::check_domain(&root) {
            Ok(_) => { print!("{SCHEMA_CHECK_OK}"); 0 }
            Err(e) => { eprintln!("fabd: check-schema: {e}"); 1 }
        },
        "check" => match cmd_check(
            &root,
            sock_override.as_deref(),
            settings_override.as_deref(),
            node_ssh_config_opt.as_deref(),
            nodes_file_opt.as_deref(),
        ) {
            Ok(out) => { println!("{out}"); 0 }
            Err(msg) => { eprintln!("{msg}"); 1 }
        },
        "init" => {
            let name = parsed
                .effective("--name")
                .next()
                .and_then(|m| m.value.as_ref())
                .map(|t| t.text.as_str())
                .unwrap_or("fabd");
            let if_absent = parsed.effective("--if-absent").next().is_some();
            let gateway_port = match parsed
                .effective("--gateway-port")
                .next()
                .and_then(|m| m.value.as_ref())
            {
                Some(tok) => match tok.text.parse::<u16>() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        eprintln!("fabd: invalid --gateway-port '{}'", tok.text);
                        return 2;
                    }
                },
                None => None,
            };
            let gateway_bind = parsed
                .effective("--gateway-bind")
                .next()
                .and_then(|m| m.value.as_ref())
                .map(|t| t.text.as_str())
                .unwrap_or("127.0.0.1");
            match cmd_init(
                &root,
                sock_override.as_deref(),
                name,
                if_absent,
                gateway_port,
                gateway_bind,
            ) {
                Ok(out) => {
                    println!("{out}");
                    0
                }
                Err(msg) => {
                    eprintln!("{msg}");
                    1
                }
            }
        }
        "serve" => match cmd_serve(
            &root,
            sock_override.as_deref(),
            settings_override.as_deref(),
            node_ssh_config_opt,
            nodes_file_opt,
        ) {
            Ok(()) => 0,
            Err(msg) => {
                eprintln!("{msg}");
                1
            }
        },
        other => {
            eprintln!("fabd: unknown subcommand '{other}' (expected 'init' or 'serve')\n{USAGE}");
            2
        }
    }
}

/// Entrypoint for the `fabd` binary.
pub fn run() -> i32 {
    let args = fleetd_infra::argv::process_args();
    run_argv(&args)
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A fresh install keeps its fabd state in `~/.fab/fabd`; every other path inside a production root is refused.
    #[test]
    fn fabd_accepts_its_own_state_root_under_dot_fab_and_refuses_the_rest() {
        use std::fs;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let home = std::env::temp_dir().join(format!("fabd-prod-fabd-{}-{nanos}", std::process::id()));
        fs::create_dir_all(home.join(".fab")).unwrap();
        let fab = home.join(".fab").join("fabd");
        assert!(installs_own_fabd(&home.join(".fab"), &fab));
        assert!(installs_own_fabd(&home.join(".fab"), &fab.join("run")));
        assert!(!installs_own_fabd(&home.join(".fab"), &home.join(".fab").join("_global")));
        assert!(!installs_own_fabd(&home.join(".fab"), &home.join(".fab").join("fabd2")));
        assert!(!installs_own_fabd(&home.join(".fleet"), &fab));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn cmd_init_replaces_symlinked_config_without_overwriting_target() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("audit11-fab-daemon-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"SENTINEL").unwrap();
        let config_path = dir.join(DEFAULT_CONFIG_FILE_NAME);
        symlink(&victim, &config_path).unwrap();

        cmd_init(&dir, None, "test-domain", false, None, "127.0.0.1").unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "SENTINEL",
            "cmd_init must atomically replace fabd.json instead of following a symlink via fs::write"
        );
        assert!(std::fs::symlink_metadata(&config_path).unwrap().file_type().is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod failopen_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fo-fab-d-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    #[test]
    fn load_fab_config_refuses_symlinked_dangling_and_nonregular_files() {
        let dir = scratch("cfg");

        // 1. Symlinked fabd.json to a valid JSON file must be refused, never followed.
        let root_link = dir.join("r-link");
        std::fs::create_dir_all(&root_link).expect("mkdir r-link");
        let real_cfg = dir.join("real-fabd.json");
        std::fs::write(&real_cfg, json!({"domain_name": "linked"}).to_string())
            .expect("write real cfg");
        symlink(&real_cfg, root_link.join(DEFAULT_CONFIG_FILE_NAME)).expect("symlink fabd.json");
        let err = load_fab_config(&root_link, None, None)
            .expect_err("load_fab_config must refuse symlinked fabd.json");
        assert!(err.contains("read"), "expected read error, got: {err}");

        // 2. Dangling symlink at fabd.json must be refused, never silently ignored.
        let root_dangling = dir.join("r-dang");
        std::fs::create_dir_all(&root_dangling).expect("mkdir r-dang");
        symlink(
            dir.join("absent-fabd.json"),
            root_dangling.join(DEFAULT_CONFIG_FILE_NAME),
        )
        .expect("symlink dangling fabd.json");
        let err = load_fab_config(&root_dangling, None, None)
            .expect_err("load_fab_config must refuse dangling symlink at fabd.json");
        assert!(err.contains("read"), "expected read error, got: {err}");

        // 3. Directory at fabd.json must be refused, never silently ignored.
        let root_dir = dir.join("r-dir");
        std::fs::create_dir_all(root_dir.join(DEFAULT_CONFIG_FILE_NAME))
            .expect("mkdir fabd.json dir");
        let err = load_fab_config(&root_dir, None, None)
            .expect_err("load_fab_config must refuse directory at fabd.json");
        assert!(err.contains("read"), "expected read error, got: {err}");

        // 4. Symlinked --settings override must be refused, never followed.
        let root_plain = dir.join("r-plain");
        std::fs::create_dir_all(&root_plain).expect("mkdir r-plain");
        let settings_link = dir.join("settings-link.json");
        symlink(real_cfg, &settings_link).expect("symlink settings");
        let err = load_fab_config(&root_plain, None, Some(&settings_link))
            .expect_err("load_fab_config must refuse symlinked --settings");
        assert!(err.contains("read"), "expected read error, got: {err}");

        // 5. Positive control: absent fabd.json and regular fabd.json still load cleanly.
        let empty = load_fab_config(&root_plain, None, None)
            .expect("absent fabd.json must still succeed");
        assert_eq!(empty.domain_id, crate::DEFAULT_DOMAIN_ID);
        std::fs::write(
            root_plain.join(DEFAULT_CONFIG_FILE_NAME),
            json!({"domain_name": "regular-domain"}).to_string(),
        )
        .expect("write regular fabd.json");
        let loaded = load_fab_config(&root_plain, None, None)
            .expect("regular fabd.json must load cleanly");
        assert_eq!(loaded.domain_id, "regular-domain");

        let _ = std::fs::remove_dir_all(dir);
    }
}
