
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

pub const DEFAULT_SOCKET_REL: &str = "run/fabd.sock";
/// Setting key controlling `fabd`'s own soft `RLIMIT_NOFILE` raise at start (0 disables; children restore inherited).
pub const NOFILE_KEY: &str = "fabd.nofile";
/// The capability probes fabd ships (as `fabd_node.rs` ships its disk policy, `diskdefaults.json`).
const CAPABILITY_BASE: &str = include_str!("capabilitydefaults.json");
pub const DEFAULT_BRIDGE_REL: &str = "run/bridge.sock";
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
            "job.service_idle_held_s" => { cfg.job_service_idle_held_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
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
            "service.stop_drain_s" => {
                let secs = v.as_u64().filter(|s| Instant::now().checked_add(Duration::from_secs(*s)).is_some())
                    .ok_or_else(|| format!("policy.{k} must be a representable whole number of seconds >= 0"))?;
                cfg.extra.insert(k.to_owned(), Value::from(secs));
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
            "source.ancestor_haves_max" | "ancestor_haves_max" => {
                if let Some(n) = value_usize(v) {
                    cfg.ancestor_haves_max = n;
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
            "placement.pin_hold_overcommit" => {
                cfg.pin_hold_overcommit = if v.is_null() { None } else {
                    Some(v.as_f64().filter(|f| f.is_finite() && *f >= 1.0)
                        .ok_or_else(|| format!("policy.{k} must be finite and >= 1, or null for placement.admit_overcommit_max (1 admits nothing past the free threads beside a pin)"))?)
                };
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
            "placement.floor_reads_measured_speed" => {
                cfg.floor_reads_measured_speed = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false (false: a speed floor reads the catalog speed alone)"))?;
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
            crate::compiler_use::NET_PERCENTILE | crate::compiler_use::NET_MARGIN | crate::compiler_use::NET_FAMILY_RUNS | crate::compiler_use::NET_REPO_RUNS => {
                crate::compiler_use::parse_net_rule(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::compiler_use::MEMORY_OWN_RUNS => {
                cfg.book_policy.memory_own_sampled_runs = crate::compiler_use::parse_memory_own(k, v)? as usize;
            }
            crate::compiler_use::MEMORY_OWN_HEADROOM => {
                cfg.book_policy.memory_own_headroom_pct = crate::compiler_use::parse_memory_own(k, v)?;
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
            key if key == crate::write_rate::LIGHT_IO => {
                crate::write_rate::validate(v)?;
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
            // One parser for this file and a live config.set (crate::grant_release::apply_policy_entry), read live by the engine.
            k if crate::grant_release::live_key(k) => { crate::grant_release::apply_policy_entry(&mut cfg.grant_policy, k, v)?; }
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
                if arr.iter().all(|item| item.as_str().is_some_and(|s| matches!(s, "release-build" | "push-proof" | "gate-authority" | "keeper") && !classes.iter().any(|c: &String| c == s) && { classes.push(s.to_owned()); true })) {
                    cfg.dispatch_class_first = classes;
                }
            }
            "placement.push_proof_key_prefix" | "push_proof_key_prefix" => if let Some(s) = v.as_str() { cfg.push_proof_key_prefix = s.to_owned(); }
            k if k == fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.key || k == "admit_io_pressure_max_pct" => if fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.kind.admissible(v) { if let Some(f) = v.as_f64() { cfg.admit_io_pressure_max_pct = f; cfg.capacity_stall_bar = Some(f); } }
            "placement.stall_psi_scope" | "stall_psi_scope" => if let Some(s) = v.as_str().filter(|s| matches!(*s, "fab" | "node")) { cfg.stall_psi_scope = s.to_owned(); }
            "placement.host_io_pressure_max_pct" => { cfg.host_io_pressure_max_pct = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
                .ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100 (0: the host's I/O stall never counts under scope fab)"))?; }
            "node.watch_calls" | "node_watch_calls" => if let Some(b) = v.as_bool() { cfg.node_watch_calls = b; }
            "node.exit_watch" | "node_exit_watch" => if let Some(b) = v.as_bool() { cfg.node_exit_watch = b; }
            crate::run_history::RUN_HISTORY_MAX_BYTES => {
                crate::run_history::validate(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::engine::LEARNED_CLAIMS | crate::engine::LEARNED_CLAIMS_LAND | crate::engine::LEARN_BY_TESTS | crate::engine::LEARNED_CLAIM_MARGIN_CORES
            | crate::engine::LEARNED_CLAIM_PRIOR_RUNS | crate::engine::LEARNED_CLAIM_PRIOR_FRESH_S => {
                crate::engine::validate_learned_claim_setting(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "placement.admit_by_measured_idle" | "placement.measured_idle_hosts" | "placement.busy_from_proc_stat"
            | "placement.stretch_exact_asks" | "placement.overcommit_kinds" | "placement.grant_lent_load" | "placement.grant_within_load"
            | "placement.learned_claim_max_factor" => {}
            "placement_health.idle_fast_speed_ratio" | "placement_health.idle_fast_duration_s" => {}
            "placement.charge_model" | "placement.charge_shadow_examples" => {}
            // Retired (crate::reserves): the gate floor, the p0 hold and its
            // preempt. Reserves lend and land work takes the land reserve first; none of these lands in `extra`.
            k if crate::reserves::retired(k) => {}
            // Retired (grant_release::retired): one resize round and one pin
            // patience replaced job.idle_claim_window_s, job.grow_past_placed, placement.exact_p0_yield_after_s and
            // node.pinned_drain_patience_s; none lands in `extra`.
            k if crate::grant_release::retired(k) => {}
            // Retired (job_feed::retired): a wait is woken by its job's change, so there is no poll to pace.
            k if crate::job_feed::retired(k) => {}
            crate::engine::idle_claims::AFTER_S | crate::engine::idle_claims::PIN_BACKFILL_S => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a nonnegative whole number of seconds"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.pinned_drain_max_hold_s" if !v.is_u64() => return Err(format!("policy.{k} must be a nonnegative whole number (0: unlimited)")),
            // crate::reserves: every reserve's lend share and yield, the kill switch and the one land floor, judged here and
            // read live from `extra` or a `config.set`.
            k if crate::reserves::validate(k, v).is_some() => {
                crate::reserves::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // crate::job_kinds: what each kind of work needs from a node, read live from `extra` or a `config.set`.
            k if crate::job_kinds::validate(k, v).is_some() => {
                crate::job_kinds::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // crate::job_view: what a job sees of its node, read live from `extra` or a `config.set`.
            k if crate::job_view::validate(k, v).is_some() => {
                crate::job_view::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // crate::light_node: fit-tier and node-class history settings, read live from `extra` or a `config.set`.
            k if crate::light_node::validate(k, v).is_some() => {
                crate::light_node::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.reboot_refuse_transient_listeners" => { cfg.reboot_refuse_transient_listeners = v.as_bool().ok_or_else(|| "policy.node.reboot_refuse_transient_listeners must be true or false".to_owned())?; }
            "node.reboot_listeners_back_s" => { cfg.reboot_listeners_back_s = v.as_u64().filter(|n| *n >= 1).ok_or_else(|| "policy.node.reboot_listeners_back_s must be at least 1".to_owned())?; }
            "node.reboot_drop_ok" => {
                let arr = v.as_array().ok_or_else(|| "policy.node.reboot_drop_ok must be a list of non-empty strings".to_owned())?;
                cfg.reboot_drop_ok = arr.iter().map(|w| w.as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| "policy.node.reboot_drop_ok must be a list of non-empty strings".to_owned())).collect::<Result<Vec<_>, _>>()?;
            }
            k if k == fleetd_infra::settings_spec::fab::JOB_SANDBOX.key => if fleetd_infra::settings_spec::fab::JOB_SANDBOX.kind.admissible(v) { if let Some(s) = v.as_str() { cfg.job_sandbox = s.to_owned(); } }
            k if k == fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.key => if fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.kind.admissible(v) { if let Some(s) = v.as_str() { cfg.job_sandbox_network = s.to_owned(); } }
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
            crate::engine::DISK_OVERFLOW_KEEP_GB => {
                // What the overflow volume keeps free beside the rooms spilled onto it (engine DEFAULT_DISK_OVERFLOW_KEEP_GB).
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of GiB"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::engine::OVERFLOW_MAX_FSYNC_MS | crate::engine::DISK_STALL_FSYNC_MS | crate::engine::OVERFLOW_MAX_IO_FULL_PCT => {
                // The overflow volume's health bars (engine overflow_health) and the hot disk's (one_jobs_stall): a number, the I/O stall a percent.
                let f = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0 && (k != crate::engine::OVERFLOW_MAX_IO_FULL_PCT || *f <= crate::engine::MAX_IO_FULL_PCT))
                    .ok_or_else(|| format!("policy.{k} must be a number of at least 0 (a percent for the I/O stall)"))?;
                cfg.extra.insert(k.to_owned(), Value::from(f));
            }
            crate::engine::OVERFLOW_HEALTH_FILE => {
                // The disk watch's per-volume 4 KiB + fsync readings file (engine overflow_health); "" judges none: space alone decides.
                let p = v.as_str().ok_or_else(|| format!("policy.{k} must be a path (\"\": space alone decides)"))?;
                cfg.extra.insert(k.to_owned(), Value::from(p));
            }
            crate::engine::OVERFLOW_HEALTH_MAX_AGE_S => {
                let n = v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of seconds"))?;
                cfg.extra.insert(k.to_owned(), Value::from(n));
            }
            "placement.spill_warm_wait_s" | "spill_warm_wait_s" => {
                // How long a spilled land gate waits for a warm target slot before it builds cold (engine DEFAULT_SPILL_WARM_WAIT_S).
                let n = v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of seconds"))?;
                cfg.extra.insert(crate::engine::SPILL_WARM_WAIT_S.to_owned(), Value::from(n));
            }
            crate::engine::SPILL_IDLE_WARM | crate::engine::SPILL_FREES_SLOT | crate::engine::SLOT_PICK_WARM => {
                cfg.extra.insert(k.to_owned(), Value::Bool(v.as_bool().ok_or_else(|| format!("policy.{k} must be a boolean"))?));
            }
            crate::engine::IDLE_FLOOR_PCTS => {
                crate::engine::parse_idle_floors(v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::engine::DISK_OVERFLOW_KEEPS => {
                crate::engine::parse_overflow_keeps(v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "placement.disk_overflow" | "disk_overflow" => {
                // The node's overflow work volume (its rendered disk policy's work role) may take a job the hot tier
                // refuses, its room made there; off (engine DEFAULT_DISK_OVERFLOW), admission judges the hot tier alone.
                cfg.extra.insert(crate::engine::DISK_OVERFLOW.to_owned(), Value::Bool(
                    v.as_bool().ok_or_else(|| format!("policy.{k} must be a boolean"))?));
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
            crate::engine::SPILL_FINISH_GAIN => { crate::engine::spill_finish_gain(v).ok_or_else(|| format!("policy.{k} must be a share from 0 to 1"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.cpu_burst" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::CAP_IDLE_FLOOR_PCT => { v.as_f64().filter(|p| (0.0..=100.0).contains(p)).ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.weight_by_claim" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // JobEngine::job_tmp_on reads them live (snap.settings, else cfg.extra).
            crate::job_tmp::MAX_GB | crate::job_tmp::NODE_PCT | crate::job_tmp::FULL_HOLD_S | crate::job_tmp::SHOWN_S | crate::job_tmp::SHOWN_PCT => { crate::job_tmp::validate(k, v).unwrap_or(Ok(()))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::start_use::LEARNED | crate::start_use::PCT | crate::start_use::RUNS | crate::start_use::KEPT | crate::start_use::QUIET_PCT => { crate::start_use::validate(k, v).unwrap_or(Ok(()))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // JobEngine::unplaceable_cores reads them live (snap.settings, else cfg.extra).
            crate::engine::UNASKED_MAX_CORES => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::LOCAL_MAX_CORES => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number (0: no bound)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::REFUSE_UNPLACEABLE | crate::engine::REQUIRE_REPO_TOOLCHAIN | crate::engine::REQUIRE_TEST_NEEDS => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::incremental::SETTING => { crate::incremental::validate(v)?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::fabtest_trial::SETTING => { crate::fabtest_trial::validate(v)?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::RUSTC_RAM_TEMPS => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of GiB (0: off)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::SPARE_CHECKOUTS => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of checkouts (0: off)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.io_weight_held" | "job.io_weight_elastic" => {
                v.as_u64().filter(|n| (1..=10_000).contains(n)).ok_or_else(|| format!("policy.{k} must be a whole number 1 to 10000"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "job.cpu_weight_class_factor" => { crate::node_runner::cpu_weight_class_factors(Some(v))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.cpu_quota_percent_per_core" | "job.cpu_weight_per_core" => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "job.target_slots_max" if v.is_array() => { parse_reserve_words::<u32>(k, v)?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "job.target_slots_max" | "job.target_slot_poll_ms" => {
                v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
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
            crate::requirements::CAPABILITY_PROBES_SETTING => {
                crate::requirements::capability_probes_sh(Some(v), "")?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::requirements::USERNS_HELPER_SETTING => {
                crate::requirements::valid_userns_helper(v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::probe::TOOLS_EVERY_S => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 0 (0: at every probe)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "node.browsers_dir" => {
                v.as_str()
                    .filter(|s| crate::node_runner::valid_browsers_dir(s))
                    .ok_or_else(|| format!("policy.{k} must be a plain path (A-Z a-z 0-9 . _ / + : @ -, no '..')"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::node_gc::GC_OUT_FETCHED_H => {
                v.as_u64().filter(|n| *n <= crate::node_gc::GC_OUT_MAX)
                    .ok_or_else(|| format!("policy.{k} must be a whole number from 0 to {}", crate::node_gc::GC_OUT_MAX))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::cold_outputs::GC_OUT_COLD_KEEP_DAYS => {
                v.as_u64().filter(|n| *n <= crate::cold_outputs::GC_OUT_COLD_KEEP_MAX_DAYS)
                    .ok_or_else(|| format!("policy.{k} must be a whole number from 0 to {}", crate::cold_outputs::GC_OUT_COLD_KEEP_MAX_DAYS))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::node_gc::GC_CAP_FROM_SLOTS | crate::node_gc::GC_OPEN_HOMES | "node.gc_docker" | "node.gc_docker_reclaim" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            k if crate::node_gc::MIRROR_GC.iter().any(|(key, _)| *key == k) => {
                v.as_u64().filter(|n| *n <= crate::node_gc::MIRROR_GC_MAX).ok_or_else(|| format!("policy.{k} must be a whole number from 0 to {}", crate::node_gc::MIRROR_GC_MAX))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::node_gc::GC_CACHE_HOLD => { crate::node_gc::parse_cache_hold(v)?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "node.gc_docker_reclaim_image" => {
                v.as_str().filter(|s| crate::node_gc::reclaim_image_ok(s))
                    .ok_or_else(|| format!("policy.{k} must be an image pinned by digest, NAME@sha256:<64 hex> (a bare tag is refused)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.gc_timeout_s" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner reads these from cfg.extra (DEFAULT_LIFELINE_ADOPT_GRACE_S, DEFAULT_LOG_STREAM_POLL_MS).
            "node.lifeline_adopt_grace_s" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner reads it from cfg.extra (DEFAULT_CACHE_CREDIT_PRESSURE_MAX_PCT).
            crate::node_runner::CACHE_CREDIT_PRESSURE => { crate::node_runner::cache_credit_pressure(Some(v)).ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100 (0: active page cache is never room)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner reads these from cfg.extra (DEFAULT_ADOPT_PROBE_RETRIES, DEFAULT_ADOPT_SSH_PER_NODE, DEFAULT_SHIP_TRIES,
            // DEFAULT_SHIP_LINK_TRIES, DEFAULT_SHIP_LINK_WAIT_MS).
            "node.adopt_probe_retries" => { v.as_u64().filter(|n| *n <= 10).ok_or_else(|| format!("policy.{k} must be a whole number from 0 to 10"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::node_runner::SHIPS_AT_ONCE | crate::node_runner::DOCKER_LEAST_CPUS | "node.ship_link_wait_ms" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::node_runner::TASKS_MAX | crate::node_runner::TASKS_PER_CORE => {
                v.as_u64().filter(|n| *n <= crate::node_runner::MAX_TASKS_MAX)
                    .ok_or_else(|| format!("policy.{k} must be a whole number from 0 to {} (0: no bound)", crate::node_runner::MAX_TASKS_MAX))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            NOFILE_KEY => {
                v.as_u64()
                    .filter(|n| *n <= fleetd_infra::nofile::MAX_TARGET)
                    .ok_or_else(|| format!("policy.{k} must be a whole number from 0 to {}", fleetd_infra::nofile::MAX_TARGET))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.adopt_ssh_per_node" | "node.ship_tries" | "node.ship_link_tries" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // engine reads it from cfg.extra (DEFAULT_ATTEMPT_HISTORY_MAX); 0 keeps none.
            // node_runner reads it from cfg.extra (DEFAULT_MAX_ARGV_BYTES): the most bytes a remote job's command may hold.
            "job.max_argv_bytes" | "job.wall_extend_max_min" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // sqlite_store ReceiptBounds reads them from cfg.extra at open.
            crate::sqlite_store::RECEIPTS_KEEP_DAYS | crate::sqlite_store::RECEIPTS_MAX => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0 (0: no bound)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // sqlite_store SnapshotBounds reads them from cfg.extra at open.
            crate::sqlite_store::WITNESS_HISTORY_KEEP_DAYS | crate::sqlite_store::WITNESS_HISTORY_MAX
            | crate::sqlite_store::ROOM_OPS_KEEP_DAYS | crate::sqlite_store::ROOM_OPS_MAX
            | crate::sqlite_store::ROOM_DELIVERIES_KEEP_DAYS | crate::sqlite_store::ROOM_DELIVERIES_MAX => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0 (0: no bound)"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // retention.rs reads them from cfg.extra.
            _ if crate::retention::KEYS.contains(&k) => {
                crate::retention::validate(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "job.attempt_history_max" => { v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // node_runner DOOR_SH reads it from cfg.extra (DEFAULT_RESIZE_MIN_INTERVAL_S): seconds, fractions allowed.
            "job.resize_min_interval_s" => {
                v.as_f64().filter(|s| s.is_finite() && *s > 0.0).ok_or_else(|| format!("policy.{k} must be a number of seconds > 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "node.log_stream_poll_ms" => { v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            // GatewayConfig::from_fab_config reads them from cfg.extra when the door starts.
            crate::door_bridge::MAX_STARTUPS | crate::door_bridge::LOG_LEVEL => { crate::door_bridge::validate(k, v).unwrap_or(Ok(()))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::MEASURED_CLAIM | crate::engine::CLAIM_SETTLE | crate::engine::CLAIM_GROWTH | crate::engine::CLAIM_GROWTH_MAX_GB | crate::engine::CREDITS_WRITTEN | crate::engine::CREDITS_LEASES | crate::engine::CLAIM_POOLED => {
                crate::engine::validate_claim_setting(k, v)?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            crate::engine::SCRATCH_UNSEEN_FLOOR | crate::engine::SCRATCH_ASK_STANDS | crate::engine::MEMORY_ASK_STANDS | crate::engine::SLOT_IDLE_PROBE => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            crate::engine::SCRATCH_SEED_FILE => { v.as_str().ok_or_else(|| format!("policy.{k} must be a path (\"\" seeds nothing)"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "placement.leased_slot_net_of_existing" => { v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; cfg.extra.insert(k.to_owned(), v.clone()); }
            "placement.leased_slot_fresh_s" => {
                v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number >= 1"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // node_runner SLOT_SWEEP_SH: keep per crate 0 and generations under 2 each turn the release sweep off.
            "job.target_slot_wait_max_s" | "job.target_slot_cap_measure_s" | "job.target_slot_closest_s" | "job.target_slot_closest_min_pct" | "job.target_slot_settle_s" | "node.warm_slot_keep_per_crate" | "node.gc_keep_generations" => {
                v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number >= 0"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "artifact.error_exit" => {
                crate::parse_artifact_error_exit(v)
                    .ok_or_else(|| format!("policy.{k} must be an exit code in 1..=254"))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            // engine/round_share.rs reads these live, from the settings over cfg.extra.
            crate::engine::round_share::LOCK_HOLD_MAX | crate::engine::round_share::LOCK_REST_PCT | crate::engine::round_share::LOCK_WAIT_ALARM => {
                crate::engine::round_share::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "dispatch.blocked_wait_rank" => { cfg.dispatch_blocked_wait_rank = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?; }
            crate::engine::overtaken::OVERTAKEN_AFTER => {
                crate::engine::overtaken::validate(k, v).unwrap_or(Ok(()))?;
                cfg.extra.insert(k.to_owned(), v.clone());
            }
            "dispatch.unplaced_reason_chars" => { cfg.unplaced_reason_chars = value_usize(v).filter(|n| *n >= 80).ok_or_else(|| format!("policy.{k} must be an integer >= 80"))?; }
            "placement.disk_written_fresh_s" => { cfg.disk_written_fresh_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be an integer >= 1"))?; }
            "placement.disk_refusal_claims_max" => { cfg.disk_refusal_claims_max = value_usize(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "node.floor_patience_s" => { cfg.node_floor_patience_s = value_u64(v).ok_or_else(|| format!("policy.{k} must be a non-negative integer"))?; }
            "read.waits_window_s" => { cfg.read_waits_window_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?; }
            "read.waits_window_max_s" => { cfg.read_waits_window_max_s = value_u64(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?; }
            "operation.max_argv_items" => { cfg.max_argv_items = value_usize(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a positive integer"))?; }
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

/// The value the running fabd reads for `key` once nothing sets it, for the keys whose live readers fall back to what this
/// fabd started with: taken from `FabConfig::default()` or the reader's own constant, so a key put back to its default is
/// that at once (crate::server put_back). None: a reader of the key takes null as unset, or only a start reads it.
pub(crate) fn built_in(key: &str) -> Option<Value> {
    use crate::{compiler_use as cu, engine as e, gate_calm as gc, grant_release as gr, node_runner as nr};
    let d = FabConfig::default();
    let (g, c, h, b, m) = (&d.grant_policy, &d.gate_calm, &d.placement_health, &d.book_policy, &d.memory_policy);
    Some(match key {
        e::OVERCOMMIT_MAX => json!(d.admit_overcommit_max), e::IDLE_FLOOR_PCT => json!(d.admit_idle_floor_pct),
        e::FLOOR_READS_MEASURED => json!(d.floor_reads_measured_speed),
        "fab.land_reserve" => json!([format!("*={}", crate::DEFAULT_LAND_RESERVE_CORES)]), "fab.land_disk_reserve_gb" => json!([format!("*={}", crate::DEFAULT_LAND_DISK_RESERVE_GB)]),
        "placement.admit_by_measured" => json!(d.admit_by_measured), "placement.gate_min_cores" => json!(d.gate_min_cores),
        "placement.pack_first" => json!(d.pack_first), "placement.pack_sleepable_last" => json!(d.pack_sleepable_last),
        "placement.rank_by_finish_all" => json!(d.rank_by_finish_all), "placement.rank_tie_margin" => json!(d.rank_tie_margin),
        "placement.finish_wait_max_s" => json!(d.finish_wait_max_s), "placement.finish_runs_min" => json!(d.finish_runs_min),
        "placement.admit_io_pressure_max_pct" => json!(d.admit_io_pressure_max_pct),
        "placement.learned_claim_runs" => json!(b.learned_claim_runs), "placement.job_tmp_min_mb" => json!(d.job_tmp_min_mb),
        "placement.learned_memory" => json!(b.learned_memory), "placement.memory_family_prior" => json!(b.memory_family_prior),
        "placement.scratch_family_prior" => json!(b.scratch_family_prior), cu::BASH_COLD_KINDS => json!(b.scratch_bash_cold_prior_kinds), cu::BASH_COLD_SCOPE => json!(b.scratch_bash_cold_scoped_prior),
        cu::MEMORY_OWN_RUNS => json!(b.memory_own_sampled_runs), cu::MEMORY_OWN_HEADROOM => json!(b.memory_own_headroom_pct),
        "placement.memory_claims" => json!(m.memory_claims), "placement.memory_claims_used" => json!(m.memory_claims_used),
        "placement.learned_scratch" => json!(d.disk_policy.learned_scratch), "placement.disk_claims" => json!(d.disk_policy.disk_claims),
        "placement.disk_claims_written" => json!(d.disk_policy.disk_claims_written),
        nr::CACHE_CREDIT_PRESSURE => json!(nr::DEFAULT_CACHE_CREDIT_PRESSURE_MAX_PCT), crate::node_gc::GC_CACHE_HOLD => json!([]),
        "node.pin_patience_s" => json!(d.pin_patience_ms() / 1000), "client.lost_grace_s" => json!(d.client_lost_grace_s),
        "artifact.error_exit" => json!(crate::DEFAULT_ARTIFACT_ERROR_EXIT), nr::TASKS_MAX => json!(nr::DEFAULT_TASKS_MAX), nr::TASKS_PER_CORE => json!(nr::DEFAULT_TASKS_PER_CORE), "job.disk_full_requeue" => json!(d.disk_full_requeue),
        "job.sandbox" => json!(d.job_sandbox), "job.sandbox_network" => json!(d.job_sandbox_network),
        "job.silence_s" => json!(d.job_silence_s), "job.silence_busy_cpu_s" => json!(d.job_silence_busy_cpu_s),
        "job.silence_declared_max_s" => json!(d.job_silence_declared_max_s), "job.service_idle_held_s" => json!(d.job_service_idle_held_s), "job.silent_snapshot_bytes" => json!(d.job_silent_snapshot_bytes),
        "disk.work_path" => json!(d.disk_work_path), "disk.work_warn_pct" => json!(d.disk_work_warn_pct), "disk.work_refuse_pct" => json!(d.disk_work_refuse_pct),
        "read.waits_window_s" => json!(d.read_waits_window_s), "read.waits_window_max_s" => json!(d.read_waits_window_max_s),
        "placement.gate_keeps_width" => json!(g.gate_keeps_width), "job.grant_release_reserve" => json!(g.grant_release_reserve),
        "job.busy_window_s" => json!(g.busy_window_s), "job.busy_window_fab_s" => json!(g.busy_window_fab_s),
        "job.grant_release_interval_s" => json!(g.grant_release_interval_s), "job.grant_release_margin" => json!(g.grant_release_margin),
        "job.grant_release_floor_cores" => json!(g.grant_release_floor_cores), "job.grant_release_grow_share" => json!(g.grant_release_grow_share),
        gr::POLICY_KEY_GRANT_RELEASE_GROW_MIN_FACTOR => json!(g.grant_release_grow_min_factor),
        "placement.learned_claim_fresh_s" => json!(g.learned_claim_fresh_s),
        gr::POLICY_KEY_HUB_PORT_PLACE_WAIT_S | gr::DOOR_SETTING_HUB_PORT_PLACE_WAIT_S => json!(g.hub_port_place_wait_s),
        "placement.p0_is_gate_class" => json!(c.p0_is_gate_class), gc::RUNQ_KEY => json!(c.gate_max_runq_per_core),
        "placement.timing_patience_s" => json!(c.timing_patience_s), gc::TIMING_LOAD_KEY => json!(c.timing_max_load_per_thread), "placement.gate_io_pressure_max_pct" => json!(c.gate_io_pressure_max_pct),
        gc::CALM_HOLD_KEY => json!(c.gate_calm_hold), gc::RECLAIM_LENT_KEY => json!(c.gate_reclaim_lent), gc::RECLAIM_MAX_KEY => json!(c.gate_reclaim_max_cores),
        "placement_health.enabled" => json!(h.enabled), "placement_health.interval_s" => json!(h.interval_s),
        "placement_health.cure_enabled" => json!(h.cure_enabled), "placement_health.idle_fast_max_load_pct" => json!(h.idle_fast_max_load_pct),
        "placement_health.threads_over_pct" => json!(h.threads_over_pct), "placement_health.runaway_p90_mult" => json!(h.runaway_p90_mult),
        "placement_health.runaway_min_s" => json!(h.runaway_min_s), "placement_health.runaway_min_samples" => json!(h.runaway_min_samples),
        "placement_health.duplicate_enabled" => json!(h.duplicate_enabled), "placement_health.stuck_enabled" => json!(h.stuck_enabled),
        "placement_health.hold_without_work_enabled" => json!(h.hold_without_work_enabled),
        "placement_health.hold_without_work_grace_s" => json!(h.hold_without_work_grace_s),
        "placement_health.hold_without_work_warn_s" => json!(h.hold_without_work_warn_s),
        "booking.ci_backlog_yield_enabled" => json!(h.ci_backlog_yield_enabled), "booking.ci_backlog_yield_s" => json!(h.ci_backlog_yield_s),
        "booking.ci_backlog_check_s" => json!(h.ci_backlog_check_s), "booking.cards_hold_cpu" => json!(h.cards_hold_cpu),
        "booking.ci_backlog_new" => json!(h.ci_backlog_new), "booking.ci_backlog_keep" => json!(h.ci_backlog_keep),
        _ => return None,
    })
}

/// One value of the fab settings file laid over the policy file's (crate::site_settings::at_start).
pub(crate) fn apply_site_setting(cfg: &mut FabConfig, k: &str, v: Value) -> Result<(), String> {
    let one = Map::from_iter([(k.to_owned(), v)]);
    apply_policy_map_checked(cfg, &one)?;
    record_taken(cfg, one.iter());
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
        record_taken(cfg, service.iter());
    }
    if let Some(policy) = obj.get("policy").and_then(Value::as_object) {
        apply_policy_map_checked(cfg, policy)?;
        record_taken(cfg, policy.iter());
    }
    apply_policy_map_checked(cfg, obj)?;
    // A flat policy key at the top of the file is policy too; the file's own fields (data_dir, domain_name) are not.
    record_taken(cfg, obj.iter().filter(|(k, v)| k.contains('.') && !v.is_object()));
    Ok(())
}

/// Record in `policy_read` each policy entry that changes what a fresh config runs, with its value: one a parser took.
/// A retired key, a value a parser refuses without an error (placement.min_idle_pct below 0, say), or one equal to the
/// built-in default moves nothing, so it is left out and capacity's fabd.policy reads it as its default, which is what
/// runs. A key no parser names is kept in `extra`, where live readers look too, so it is recorded.
fn record_taken<'a>(cfg: &mut FabConfig, entries: impl Iterator<Item = (&'a String, &'a Value)>) {
    let base = FabConfig::default();
    let base_said = format!("{base:?}");
    for (k, v) in entries {
        let mut probe = base.clone();
        if apply_policy_entry(&mut probe, k, v).is_ok() && format!("{probe:?}") != base_said {
            cfg.policy_read.insert(k.clone(), v.clone());
        } else {
            cfg.policy_read.remove(k);
        }
    }
}

/// Load `FabConfig` for `state_root` from `<state_root>/fabd.json` plus optional `--settings` and `--socket` overrides.
pub fn load_fab_config(
    state_root: &Path,
    socket_override: Option<&Path>,
    settings_override: Option<&Path>,
) -> Result<FabConfig, String> {
    let mut cfg = FabConfig::for_dir(state_root);
    cfg.settings_overlay = settings_override.map(Path::to_path_buf);
    cfg.socket_path = socket_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_root.join(DEFAULT_SOCKET_REL));
    // What fabd ships, laid down first so a site's own fabd.json and settings override win over it key by key.
    let shipped: Value = serde_json::from_str(CAPABILITY_BASE).map_err(|e| format!("fabd: parse capabilitydefaults.json: {e}"))?;
    apply_policy_map_checked(&mut cfg, shipped.as_object().ok_or("capabilitydefaults.json must hold one object")?)?;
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
    let key = crate::requirements::CAPABILITY_PROBES_SETTING;
    if let (Some(Value::Object(site)), Some(Value::Object(ours))) = (cfg.extra.get_mut(key), shipped.get(key)) {
        for (name, probe) in ours { site.entry(name.clone()).or_insert_with(|| probe.clone()); }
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
                .unwrap_or_else(|| root.join(DEFAULT_SOCKET_REL))
                .display()
                .to_string(),
            "existing": true,
        }));
    }
    let sock_path = socket_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.join(DEFAULT_SOCKET_REL));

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
    /// The stated thread count; None when the inventory states none (or zero).
    threads: Option<u32>,
    catalog_speed_milli: Option<u32>,
    ram_gb: Option<u64>,
    disk_free_gb: Option<u64>,
    tmp_tmpfs_mb: Option<u64>,
    reserve: crate::store::NodeReserve,
    hot_dir: Option<String>,
    capabilities: Option<Value>,
    volumes: Option<Value>,
    login: Option<crate::node_contact::StatedLogin>,
}

/// Which nodes fabd may dial from here on: the rows just read. Files that name no box at all say nothing of any.
/// The lent machines (crate::lent) are no inventory's: their own rows say how they are dialed.
fn learn_contact(cfg: &FabConfig, (specs, read): &Inventory) {
    crate::lent::learn(cfg);
    cfg.node_contact.learn(read.iter().any(|(executor, names_any)| *names_any && executor != crate::lent::EXECUTOR)
        .then(|| specs.iter().filter(|s| s.executor != crate::lent::EXECUTOR).map(|s| (s.host.clone(), s.login.clone())).collect()));
}

/// The boxes the inventory files name for work, and for each executor whose file was read, whether that file names any box
/// at all (one decommissioned or left out is named too).
type Inventory = (Vec<InventoryNodeSpec>, BTreeMap<String, bool>);

fn load_inventory_nodes(
    root: &Path,
    cfg: &FabConfig,
    nodes_file_override: Option<&Path>,
    refused_reserve: impl Fn(&str, &str),
) -> Result<Inventory, String> {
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

    let mut read: BTreeMap<String, bool> = BTreeMap::new();
    let mut by_host: BTreeMap<String, InventoryNodeSpec> = BTreeMap::new();
    for (exec_id, nodes_path, node_root, excluded) in sources {
        let raw = fleetd_infra::fs::read_regular(&nodes_path)
            .map_err(|e| format!("fabd: read node inventory {}: {e}", nodes_path.display()))?;
        let text = String::from_utf8(raw)
            .map_err(|e| format!("fabd: decode node inventory {}: {e}", nodes_path.display()))?;
        let doc: toml::Table = toml::from_str(&text)
            .map_err(|e| format!("fabd: parse node inventory {}: {e}", nodes_path.display()))?;
        let names_any = read.entry(exec_id.clone()).or_default();
        let Some(rows) = doc.get("node").and_then(toml::Value::as_array) else {
            continue;
        };
        for row in rows.iter().filter_map(toml::Value::as_table) {
            *names_any |= row.get("host").and_then(toml::Value::as_str).is_some_and(|s| !s.is_empty());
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
            // It turns a data-removing reclaim on for this node (node_gc::NodeGcPolicy::caps): a typo refuses the load
            // instead of reading as the policy's word.
            if caps.and_then(|c| c.get(crate::node_gc::RECLAIM_CAPABILITY)).is_some_and(|v| !v.is_bool()) {
                return Err(format!("fabd: node inventory {}: node {host}: capabilities.{} must be true or false",
                    nodes_path.display(), crate::node_gc::RECLAIM_CAPABILITY));
            }
            let reserve = row.get("reserve").and_then(toml::Value::as_table);
            let threads = caps
                .and_then(|c| c.get("threads").or_else(|| c.get("cores")))
                .and_then(toml::Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0);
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
            let reserve = inventory_reserve(reserve, crate::now_ms() as f64 / 1000.0).map_err(|why| {
                refused_reserve(host, &why);
                format!("fabd: node inventory {}: node {host}: {why}", nodes_path.display())
            })?;
            let hot_dir = caps
                .and_then(|c| c.get("hot_root"))
                .and_then(toml::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut capabilities = caps.map(|c| crate::fabd_node::toml_to_json(&toml::Value::Table(c.clone())));
            if let Some(obj) = capabilities.as_mut().and_then(Value::as_object_mut) {
                obj.remove("volumes");
            }
            let volumes_tbl = row
                .get("volumes")
                .or_else(|| caps.and_then(|c| c.get("volumes")))
                .and_then(toml::Value::as_table);
            let volumes = match volumes_tbl {
                Some(vt) => Some(crate::cold_outputs::parse_inventory_volumes(
                    vt,
                    host,
                    &format!("fabd: node inventory {}", nodes_path.display()),
                )?),
                None => None,
            };
            by_host.entry(host.to_owned()).or_insert(InventoryNodeSpec {
                host: host.to_owned(),
                executor: exec_id.clone(),
                node_root: node_root.clone(),
                threads,
                catalog_speed_milli,
                ram_gb,
                disk_free_gb,
                tmp_tmpfs_mb,
                reserve,
                hot_dir,
                capabilities,
                volumes,
                login: row.get("login").and_then(toml::Value::as_table)
                    .map(|l| crate::node_contact::StatedLogin { user: l.get("user").and_then(toml::Value::as_str).map(str::to_owned) }),
            });
        }
    }
    // The machines lent for a time, each from the row its join wrote: what they measured is refreshed as an inventory's is.
    let lent = crate::lent::rows(cfg);
    if !lent.is_empty() { read.insert(crate::lent::EXECUTOR.to_owned(), true); }
    for (host, row) in lent {
        by_host.entry(host.clone()).or_insert_with(|| InventoryNodeSpec {
            host, executor: crate::lent::EXECUTOR.to_owned(), node_root: Some(row.root), threads: Some(row.cores), catalog_speed_milli: None, ram_gb: Some(row.ram_gb),
            disk_free_gb: Some(row.disk_free_gb), tmp_tmpfs_mb: None, reserve: Default::default(), hot_dir: None, capabilities: None, volumes: None, login: None,
        });
    }
    Ok((by_host.into_values().collect(), read))
}

/// Registers the inventory's new nodes and refreshes the known ones. Answers why each new node was refused enrolment; one
/// refused node stops no other.
pub fn ensure_inventory_nodes(
    root: &Path,
    svc: &FabService,
    nodes_file_override: Option<&Path>,
) -> Result<Vec<String>, String> {
    // Only publish the rejected host and field, never inventory contents or paths.
    let inventory = load_inventory_nodes(root, svc.config(), nodes_file_override, |host, why| {
        if let Ok(mut error) = svc.inventory_error.lock() {
            *error = Some((host.to_owned(), why.to_owned()));
        }
    })?;
    let (specs, read) = &inventory;
    if let Ok(mut error) = svc.inventory_error.lock() { *error = None; }
    let existing: BTreeSet<String> = svc
        .store()
        .lock()
        .map_err(|_| "fabd: store lock poisoned".to_owned())?
        .snapshot()
        .nodes
        .keys()
        .cloned()
        .collect();
    {
        let store = svc.store();
        let mut guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
        // Cores come from the inventory alone, so a box with any was in the last good list. A file that names no box is a write
        // cut short, not every box taken out at once: that list stands, as when the file does not read.
        for (executor, _) in read.iter().filter(|(_, names_any)| !**names_any) {
            let held = guard.snapshot().nodes.values().filter(|n| n.total_cores > 0 && n.executor.as_ref() == Some(executor)).count();
            if held > 0 {
                return Err(format!("fabd: the node inventory of {executor} names no box, and {held} are in use from its last good list"));
            }
        }
        let mut changed = false;
        for spec in specs.iter().filter(|s| existing.contains(&s.host)) {
            if let Some(node) = guard.snapshot_mut().nodes.get_mut(&spec.host) {
                changed |= refresh_from_inventory(node, spec);
            }
        }
        // A box the inventory no longer names (gone, renamed, decommissioned, excluded) keeps its record but not the cores the
        // inventory gave it: it takes no new work from this reload on, as a restart reads it. Named again, it has them again.
        let named: BTreeSet<&str> = specs.iter().map(|s| s.host.as_str()).collect();
        let dropped = |n: &crate::store::NodeRecord| n.total_cores > 0 && !named.contains(n.host.as_str())
            && n.executor.as_ref().is_some_and(|e| read.contains_key(e));
        if guard.snapshot().nodes.values().any(dropped) {
            guard.snapshot_mut().nodes.values_mut().filter(|n| dropped(n)).for_each(|n| n.total_cores = 0);
            changed = true;
        }
        if changed {
            guard.commit().map_err(|e| format!("fabd: record the node inventory: {e}"))?;
        }
    }
    // Only a list taken as good says who is dialed: one refused above leaves the last good one standing here too.
    learn_contact(svc.config(), &inventory);
    for host in svc.fence_left_nodes().map_err(|e| format!("fabd: fence nodes the inventory left out: {e}"))? {
        eprintln!("fabd: node {host}: {}", crate::node_contact::left_words(&host));
    }
    let specs = inventory.0;
    let mut refused = ensure_visits(svc)?;
    if specs.is_empty() { return Ok(refused); }
    let admin = domain_admin_name(svc)?;
    for spec in specs {
        if existing.contains(&spec.host) {
            continue;
        }
        if let Some(why) = crate::server::enrol_refusal(svc.config(), &spec.host, Some(&spec.executor)) {
            refused.push(why);
            continue;
        }
        let mut req = json!({
            "host": spec.host,
            "total_cores": spec.threads.unwrap_or(1),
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
            for (key, value) in reserve_fields(spec.reserve) {
                if let Some(v) = value { m.insert(key.into(), v); }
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
            if let Some(vols) = spec.volumes {
                m.insert("volumes".into(), vols);
            }
        }
        svc.dispatch(&admin, "node.register", req)
            .map_err(|e| format!("fabd: register inventory node '{}': {e}", spec.host))?;
    }
    Ok(refused)
}

/// Registers the computers a job only visits (crate::visit), from their rows in fabd.json, and keeps their records to them.
/// Answers why each row, or its enrolment, was refused.
fn ensure_visits(svc: &FabService) -> Result<Vec<String>, String> {
    let (rows, mut refused) = crate::visit::rows(svc.config());
    for (host, visit) in rows {
        let had = svc.store().lock().map_err(|_| "fabd: store lock poisoned".to_owned())?.snapshot().nodes.get(&host).cloned();
        let mut fields = crate::visit::node_fields(&visit);
        fields["host"] = json!(host);
        if let Some(node) = had {
            // Another driver's box of that name is no visited computer until it is removed: its record holds what fab keeps there.
            if node.executor.as_deref() != fields["executor"].as_str() { refused.push(crate::visit::another_kind(&host)); continue; }
            // The same executor is the same computer, whatever else its record says. The nodes table keeps no cores and no
            // capabilities, so a restart reads it without them: the row states them again, over anything added since.
            let store = svc.store();
            let mut guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
            let Some(node) = guard.snapshot_mut().nodes.get_mut(&host) else { continue };
            let before = node.clone();
            node.total_cores = 1;
            for key in ["capabilities", "auto_place"] { node.extra.insert(key.to_owned(), fields[key].clone()); }
            if *node != before { guard.commit().map_err(|e| format!("fabd: record the visited computer '{host}': {e}"))?; }
            continue;
        }
        if let Some(why) = crate::server::enrol_refusal(svc.config(), &host, fields["executor"].as_str()) { refused.push(why); continue; }
        svc.dispatch(&domain_admin_name(svc)?, "node.register", fields)
            .map_err(|e| format!("fabd: register the visited computer '{host}': {e}"))?;
    }
    Ok(refused)
}

/// Registration and refresh keep the standing fields separate from the expiring adjustment.
fn reserve_fields(r: crate::store::NodeReserve) -> [(&'static str, Option<Value>); 3] {
    [
        ("reserve_ram_gb", r.ram_gb.map(|v| json!(v))),
        ("reserve_threads", r.threads.map(|v| json!(v))),
        ("reserve_situational", r.situational.map(|v| json!(v))),
    ]
}

/// Expired adjustments need no reload to stop applying (NodeReserve::at). Ignore their payload
/// on a fresh load; an active adjustment must name valid values for every key it overrides.
fn inventory_reserve(reserve: Option<&toml::Table>, now_s: f64) -> Result<crate::store::NodeReserve, String> {
    let ram = |t: &toml::Table| t.get("ram_gb")
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
        .filter(|f| f.is_finite() && *f >= 0.0);
    let threads = |t: &toml::Table| t.get("threads").and_then(toml::Value::as_integer).and_then(|n| u32::try_from(n).ok());
    let Some(reserve) = reserve else { return Ok(Default::default()) };
    let standing = crate::store::NodeReserve { ram_gb: ram(reserve), threads: threads(reserve), situational: None };
    let Some(sit) = reserve.get("situational") else { return Ok(standing) };
    let sit = sit.as_table().ok_or("reserve.situational must be a table { threads, ram_gb, until, why }")?;
    let until = match sit.get("until") {
        Some(toml::Value::String(s)) => fleetd_infra::settings_until::parse_until_str(s),
        Some(toml::Value::Datetime(d)) => fleetd_infra::settings_until::parse_until_str(&d.to_string()),
        Some(toml::Value::Integer(n)) => Some(*n as f64).filter(|u| *u > 0.0),
        Some(toml::Value::Float(f)) => Some(*f).filter(|u| *u > 0.0 && u.is_finite()),
        _ => None,
    }.ok_or("reserve.situational needs an until (an RFC3339 time or unix seconds): a situational reserve ends")?;
    if sit.get("why").and_then(toml::Value::as_str).is_none_or(|w| w.trim().is_empty()) {
        return Err("reserve.situational needs a why: the situation it answers, so its end can be checked".to_owned());
    }
    if now_s >= until { return Ok(standing); }
    for key in sit.keys() {
        if !matches!(key.as_str(), "threads" | "ram_gb" | "until" | "why") {
            return Err(format!("reserve.situational.{key} is unknown; override threads or ram_gb"));
        }
    }
    let threads = sit.get("threads").map(|_| threads(sit).ok_or("reserve.situational.threads must be a nonnegative u32 integer")).transpose()?;
    let ram_gb = sit.get("ram_gb").map(|_| ram(sit).ok_or("reserve.situational.ram_gb must be a finite nonnegative number")).transpose()?;
    if threads.is_none() && ram_gb.is_none() {
        return Err("reserve.situational needs threads or ram_gb".to_owned());
    }
    let situational = Some(crate::store::SituationalReserve { until, threads, ram_gb });
    Ok(crate::store::NodeReserve { situational, ..standing })
}

/// The inventory's facts for a node fabd already holds.
fn refresh_from_inventory(node: &mut crate::store::NodeRecord, spec: &InventoryNodeSpec) -> bool {
    let before = node.clone();
    // A record with no count and an inventory that states none reads 1, as at registration.
    node.total_cores = spec.threads.unwrap_or(node.total_cores.max(1));
    node.catalog_speed_milli = spec.catalog_speed_milli.or(node.catalog_speed_milli);
    if let Some(gb) = spec.ram_gb.filter(|gb| *gb > 0) {
        node.memory_total_bytes = gb.saturating_mul(crate::BYTES_PER_GIB);
    }
    if node.disk_total_bytes == 0 {
        node.disk_total_bytes = spec.disk_free_gb.map_or(0, |gb| gb.saturating_mul(crate::BYTES_PER_GIB));
    }
    // A capability the inventory states: dropped there, it is gone here, without a restart.
    if spec.capabilities.is_some() {
        node.tmp_tmpfs_mb = spec.tmp_tmpfs_mb;
    }
    for (key, value) in [("node_root", spec.node_root.clone()), ("hot_dir", spec.hot_dir.clone())] {
        if let Some(value) = value {
            node.extra.entry(key.to_owned()).or_insert(Value::String(value));
        }
    }
    if let Some(mut caps) = spec.capabilities.clone() {
        if let Some(stated) = caps.as_object_mut() {
            for kind in [crate::requirements::PROBE, crate::requirements::HOST_FACT, crate::requirements::LEAN_TOOLCHAIN].into_iter().chain(crate::requirements::JOB_ASK_KINDS) {
                stated.remove(kind);
            }
            if let Some(had) = node.extra.get("capabilities").and_then(Value::as_object) {
                for kind in crate::probe::PROBE_CAPABILITIES {
                    if let Some(reading) = had.get(kind) {
                        stated.insert(kind.to_owned(), reading.clone());
                    }
                }
            }
        }
        node.extra.insert("capabilities".to_owned(), caps);
    }
    // Clear any legacy nested capabilities.volumes even when the parent capabilities table was removed from inventory.
    if let Some(caps_obj) = node.extra.get_mut("capabilities").and_then(Value::as_object_mut) {
        caps_obj.remove("volumes");
    }
    match spec.volumes.clone() {
        Some(v) => { node.extra.insert("volumes".to_owned(), v); }
        None => { node.extra.remove("volumes"); }
    }
    for (key, value) in reserve_fields(spec.reserve) {
        match value {
            Some(v) => { node.extra.insert(key.to_owned(), v); }
            None => { node.extra.remove(key); }
        }
    }
    *node != before
}

/// How often a serving fabd re-reads its node inventory.
pub const INVENTORY_RELOAD_EVERY: Duration = Duration::from_secs(30);

pub fn spawn_inventory_reload(
    root: &Path,
    svc: &Arc<FabService>,
    nodes_file_override: Option<&Path>,
    every: Duration,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let (root, nodes_file) = (root.to_path_buf(), nodes_file_override.map(Path::to_path_buf));
    let weak = Arc::downgrade(svc);
    std::thread::Builder::new().name("fabd-inventory".into()).spawn(move || {
        let (mut said, mut stray, mut unjudged): (Option<String>, Option<String>, Option<String>) = (None, None, None);
        let mut site = crate::site_settings::Held::default();
        let mut said_refused: Vec<String> = Vec::new();
        loop {
            // Said at the start and when it changes, as the line below.
            if let Some(now) = weak.upgrade().and_then(|svc| land_keys_unjudged(&svc)) {
                if unjudged.as_ref() != Some(&now) && !(now.is_empty() && unjudged.is_none()) {
                    eprintln!("fabd: {}", if now.is_empty() { "every repo has a principal that may land: a land key counts only from one of those" } else { now.as_str() });
                }
                unjudged = Some(now);
            }
            if let Some(svc) = weak.upgrade() { for line in site.take(&svc) { eprintln!("fabd: fab settings: {line}"); } }
            // Said at the start and when it changes. An inventory that does not read is said below, and changes nothing here.
            if let Some(Ok(now)) = weak.upgrade().map(|svc| stray_overflow_keeps(&root, &svc, nodes_file.as_deref())) {
                if let Some(s) = now.as_ref().filter(|_| now != stray) { eprintln!("fabd: {s}; that keep holds nothing"); }
                stray = now;
            }
            let until = Instant::now() + every;
            loop {
                if weak.upgrade().is_none_or(|s| s.is_draining()) {
                    return;
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(250)));
            }
            let Some(svc) = weak.upgrade() else { return };
            match ensure_inventory_nodes(&root, &svc, nodes_file.as_deref()) {
                Ok(refused) => {
                    said = None;
                    for why in refused.iter().filter(|why| !said_refused.contains(why)) {
                        eprintln!("fabd: inventory: {why}");
                    }
                    said_refused = refused;
                }
                Err(e) => {
                    if said.as_deref() != Some(e.as_str()) {
                        eprintln!("fabd: inventory reload: {e}; the node records stay as they were");
                    }
                    said = Some(e);
                }
            }
        }
    })
}

/// What to say of the repos where nobody holds a land right, so any submitter's land key counts there (server.rs
/// judge_land_key); empty when there is none, None when the store cannot be read.
fn land_keys_unjudged(svc: &FabService) -> Option<String> {
    const NAMED: usize = 8; // the rest is counted: a long registry stays one readable line
    let store = svc.store();
    let repos = crate::policy::PolicyEngine::repos_without_land_right(store.lock().ok()?.as_ref());
    if repos.is_empty() { return Some(String::new()); }
    let more = repos.len().saturating_sub(NAMED);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    Some(format!("WARNING: LAND KEYS NOT JUDGED in {} repo(s): no principal holds job.land or land.write there, so a job whose key names land work ranks as land work whoever sent it: {}{more}",
        repos.len(), repos.iter().take(NAMED).cloned().collect::<Vec<_>>().join(", ")))
}

/// What to say of the overflow keeps in force (placement.disk_overflow_keeps) whose box the node inventory does not name.
/// A box renamed or taken out of the inventory keeps its node record, so the records alone never say it, and under its new
/// name it has the default keep. With no inventory the records stand in.
fn stray_overflow_keeps(root: &Path, svc: &FabService, nodes_file_override: Option<&Path>) -> Result<Option<String>, String> {
    let mut known: BTreeMap<String, ()> = load_inventory_nodes(root, svc.config(), nodes_file_override, |_, _| {})?.0
        .into_iter().map(|n| (n.host, ())).collect();
    let store = svc.store();
    let guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
    let snap = guard.snapshot();
    let no_inventory = known.is_empty();
    known.extend(snap.nodes.keys().filter(|h| no_inventory || h.as_str() == "local").map(|h| (h.clone(), ())));
    Ok(crate::live_setting(&snap.settings, svc.config(), crate::engine::DISK_OVERFLOW_KEEPS)
        .and_then(|keeps| crate::engine::overflow_keeps_strays(keeps, &known)))
}

/// The domain admin fabd acts as for its own registrations: one the fab database names, never a hardcoded "root".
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
    let gw_cfg = crate::door_bridge::GatewayConfig::from_fab_config(&cfg, bridge_sock.clone(), crate::door_bridge::BRIDGE_PROBE_TIMEOUT)
        .map_err(|e| format!("fabd: check: gateway: {e}"))?;
    let (inv_nodes, _) = load_inventory_nodes(root, &cfg, nodes_file_override, |_, _| {})?;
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
    let sqlite_domain = if sqlite_present {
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
        "sqlite_present": sqlite_present, "admin_token_present": admin_token_present, "prior_domain": sqlite_domain,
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
    // config.set's ledger row goes where `fleet settings history` reads fab's (crate::policy_file).
    let fab_home = fleetd_infra::fabhome::fab_home();
    cfg.settings_ledger = fab_home.as_ref().map(|h| h.join(crate::policy_file::LEDGER_REL));
    cfg.fleet_settings = fleetd_infra::fabhome::fleet_home_in(&|k| std::env::var(k).ok()).map(|h| h.join("_global/settings.json"));
    cfg.site_settings = fab_home.map(|h| h.join(crate::site_settings::FILE_REL));
    for line in crate::site_settings::at_start(&mut cfg) { eprintln!("fabd: fab settings: {line}"); }
    let nofile_target = cfg
        .extra
        .get(NOFILE_KEY)
        .and_then(Value::as_u64)
        .unwrap_or(fleetd_infra::nofile::DEFAULT_TARGET);
    if let Err(e) = fleetd_infra::nofile::raise_soft_limit(nofile_target) {
        eprintln!("fabd: nofile ({NOFILE_KEY}={nofile_target}): {e}");
    }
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
    let gw_cfg = crate::door_bridge::GatewayConfig::from_fab_config(&cfg, bridge_sock.clone(), crate::door_bridge::BRIDGE_PROBE_TIMEOUT)
        .map_err(|e| format!("fabd: gateway: {e}"))?;
    // Validate inventory.toml fail-closed before binding sockets or spawning threads.
    // Its rows say whom fabd may dial, and opening the service re-adopts running attempts over ssh.
    learn_contact(&cfg, &load_inventory_nodes(root, &cfg, nodes_file_override.as_deref(), |_, _| {})?);

    let domain_id = cfg.domain_id.clone();
    let svc = Arc::new(FabService::open_ready(cfg, |svc| {
        let refused = ensure_local_node(svc).and_then(|()| ensure_inventory_nodes(root, svc, nodes_file_override.as_deref())).map_err(crate::FabError::internal)?;
        for why in refused { eprintln!("fabd: inventory: {why}"); }
        Ok(())
    }).map_err(|e| format!("fabd: start: {e}"))?);
    {
        let store = svc.store();
        let guard = store.lock().map_err(|_| "fabd: start: the store lock is poisoned".to_owned())?;
        let snap = guard.snapshot();
        for (what, list) in [("in force", snap.bookings.past_first()), ("displaced", snap.displaced_bookings.past_first())] {
            if !list.is_empty() {
                eprintln!("fabd: bookings: carries {} {what} past the first of their nodes ({}); an older fabd reads only each node's first, and these hold nothing under it", list.len(), list.join(", "));
            }
        }
    }
    spawn_inventory_reload(root, &svc, nodes_file_override.as_deref(), INVENTORY_RELOAD_EVERY)
        .map_err(|e| format!("fabd: spawn inventory reload thread: {e}"))?;
    crate::lent::spawn(&svc).map_err(|e| format!("fabd: spawn the lent machines' thread: {e}"))?;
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
    let stop_s = svc.config().extra.get("service.stop_drain_s").and_then(Value::as_u64).unwrap_or(crate::DEFAULT_STOP_DRAIN_S);
    svc.drain_listeners(Instant::now().checked_add(Duration::from_secs(stop_s)));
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
    end_the_rest(svc);
    joined.map_err(|e| format!("fabd: serve: {e}"))?;
    bridge_joined.map_err(|e| format!("fabd: bridge serve: {e}"))
}

/// The last of a stop: the service closed (its attempt workers joined), then what no worker waits for any more is ended: a probe, a source push or a node's clean-up still in its ssh or git, and the shared ssh masters that did not leave by themselves.
fn end_the_rest(svc: Arc<FabService>) {
    let (store, data_dir) = (svc.store(), svc.config().data_dir.clone());
    // A thread that still holds the service keeps it open: it is not closed here, nor by that thread under the lock below.
    if let Err(held) = Arc::try_unwrap(svc).map(drop) { std::mem::forget(held); }
    // From here on nothing is written, so no call ended below is recorded as its job's or its node's failure.
    let until = Instant::now() + fleetd_infra::proc::EXIT_TAIL;
    let closed = loop {
        match store.try_lock() {
            Ok(guard) => break Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => break Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < until => std::thread::sleep(BIND_POLL),
            Err(std::sync::TryLockError::WouldBlock) => break None,
        }
    };
    let Some(closed) = closed else {
        eprintln!("fabd: stop: a thread holds the store; what it started is left to the service manager");
        return;
    };
    std::mem::forget(closed);
    let ended = fleetd_infra::proc::end_left_children("fabd", &[]);
    let masters = crate::node_runner::end_ssh_masters(&data_dir);
    if !ended.is_empty() || masters > 0 { eprintln!("fabd: stop: ended {} calls still running and {masters} shared ssh masters; exiting", ended.len()); }
}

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

pub fn ensure_local_node(svc: &FabService) -> Result<(), String> {
    let local_boot = read_local_boot_id();
    let cores = default_executor_is_local(svc.config())
        .then(|| crate::engine::local_host_cores(svc.config().local_cgroup_root.as_deref()));
    {
        let store = svc.store();
        let mut guard = store.lock().map_err(|_| "fabd: store lock poisoned".to_owned())?;
        let (mut found_local_host, mut changed) = (false, false);
        for node in guard.snapshot_mut().nodes.values_mut() {
            if node.host != "local" && node.executor.as_deref() != Some("local") {
                continue;
            }
            if node.host == "local" {
                found_local_host = true;
                if let Some(c) = cores.filter(|&c| node.total_cores == 0 || node.total_cores > c) {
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
        Some("src") => {
            let cfg = match crate::mirror::MirrorConfig::from_env_or(&FabConfig::default().data_dir) {
                Ok(c) => c,
                Err(e) => { eprintln!("fab src: {e}"); return 1; }
            };
            let seat = ["FLEET_CHAT_NAME", "FAB_CHAT_NAME"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_default();
            let got = crate::mirror::cmd_src(&cfg, &argv[1..], &seat, None, None);
            print!("{}", got.stdout);
            eprint!("{}{}", got.stderr, if got.stderr.is_empty() || got.stderr.ends_with('\n') { "" } else { "\n" });
            return got.rc;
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

#[cfg(test)]
mod inventory_reserve_tests {
    use super::*;

    fn loaded(reserve: &str) -> Result<(Option<f64>, Option<u32>), String> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fab-inventory-reserve-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("inventory.toml");
        std::fs::write(&path, format!("[[node]]\nhost = \"node-a\"\ncapabilities = {{ threads = 128 }}\nreserve = {reserve}\n")).expect("write");
        let out = load_inventory_nodes(&dir, &FabConfig::default(), Some(&path), |_, _| {});
        let _ = std::fs::remove_dir_all(&dir);
        out.map(|(specs, _)| specs[0].reserve.at(crate::now_ms() as f64 / 1000.0))
    }

    fn with_inventory(test: impl FnOnce(&FabService, &Path)) {
        let dir = std::env::temp_dir().join(format!("fab-reserve-{}-{:?}", std::process::id(), std::thread::current().id()));
        crate::sqlite_store::SqliteStore::initialize(&dir, "reserve").unwrap();
        let svc = FabService::open(FabConfig::for_dir(&dir)).unwrap();
        test(&svc, &dir.join("inventory.toml"));
        drop(svc);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn reload(svc: &FabService, path: &Path, fields: &str) -> Result<(), String> {
        std::fs::write(path, format!(r#"[[node]]
host = "node-a"
capabilities = {{ threads = 128 }}
reserve = {{ threads = 4, ram_gb = 64, situational = {{ {fields}, until = 32472144000, why = "gate" }} }}
"#)).unwrap();
        ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).map(drop)
    }

    fn capacity(svc: &FabService) -> Value {
        svc.dispatch("root", "capacity.read", json!({"host":"node-a"})).unwrap()["nodes"][0].clone()
    }

    #[test]
    fn malformed_active_override_names_the_field_in_capacity() {
        with_inventory(|svc, path| {
            reload(svc, path, "threads = 0").unwrap();
            for (bad, key) in [("threads = -1", "threads"), ("threads = 4294967296", "threads"),
                ("threads = 5, ram_gb = nan", "ram_gb"), ("ram_gb = -1", "ram_gb"), ("threds = 8", "threds")] {
                let err = reload(svc, path, bad).unwrap_err();
                let row = capacity(svc);
                let field = format!("reserve.situational.{key}");
                assert!(err.contains("node-a") && err.contains(&field), "{err}");
                assert!(row["inventory_error"].as_str().unwrap().contains(&field), "{row}");
                assert_eq!(row["reserve_cores"], 0);
            }
            reload(svc, path, "ram_gb = 0").unwrap();
            let row = capacity(svc);
            assert!(row["inventory_error"].is_null());
            assert_eq!(row["reserve_cores"], 4);
            assert_eq!(row["reserve_ram_gb"], 0.0);
        });
    }

    #[test]
    fn a_ram_tmp_size_the_inventory_drops_is_gone_from_the_node() {
        with_inventory(|svc, path| {
            let load = |caps: &str| {
                std::fs::write(path, format!("[[node]]\nhost = \"node-a\"\ncapabilities = {{ threads = 128{caps} }}\n")).unwrap();
                ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).unwrap();
                crate::engine::declared_tmp_tmpfs_mb(&svc.store().lock().unwrap().snapshot().nodes["node-a"])
            };
            assert_eq!([load(", tmp_tmpfs_mb = 9319"), load(", tmp_tmpfs_mb = 4096"), load("")], [Some(9319), Some(4096), None]);
        });
    }

    #[test]
    fn unreadable_inventory_cannot_extend_the_last_good_reserve() {
        with_inventory(|svc, path| {
            reload(svc, path, "threads = 76, ram_gb = 90").unwrap();
            assert_eq!(capacity(svc)["reserve_cores"], 76);
            std::fs::remove_file(path).unwrap();
            assert!(ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).is_err());
            // Advance the cached deadline instead of sleeping through a real reload period.
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            let node = guard.snapshot_mut().nodes.get_mut("node-a").unwrap();
            let cached = node.reserve();
            assert_eq!(cached.at(32472143999.0), (Some(90.0), Some(76)));
            assert_eq!(cached.at(32472144000.0), (Some(64.0), Some(4)));
            node.extra.get_mut("reserve_situational").unwrap()["until"] = json!(1);
            drop(guard);
            let row = capacity(svc);
            assert_eq!(row["reserve_cores"], 4);
            assert_eq!(row["reserve_ram_gb"], 64.0);
        });
    }

    /// A box renamed in the inventory keeps its old node record (nothing takes one out), so its keep was never said to hold
    /// nothing, while under the new name the box had the default.
    #[test]
    fn an_overflow_keep_of_a_renamed_box_is_named() {
        with_inventory(|svc, path| {
            let boxes = |other: &str| {
                std::fs::write(path, format!("[[node]]\nhost = \"node-a\"\ncapabilities = {{ threads = 8 }}\n[[node]]\nhost = \"{other}\"\ncapabilities = {{ threads = 8 }}\n")).unwrap();
                ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).unwrap();
                stray_overflow_keeps(path.parent().unwrap(), svc, Some(path)).unwrap()
            };
            assert_eq!(boxes("node-b"), None, "no keeps");
            svc.dispatch("root", "config.set", json!({"key": crate::engine::DISK_OVERFLOW_KEEPS, "value": ["node-b=120"]})).unwrap();
            assert_eq!(boxes("node-b"), None);
            let said = boxes("node-c").expect("the keep names a box the inventory does not");
            assert!(said.contains("no node is named node-b (nodes: node-a, node-c)"), "{said}");
            assert!(svc.store().lock().unwrap().snapshot().nodes.contains_key("node-b"), "its record stays");
            assert_eq!(boxes("node-b"), None, "named again");
        });
    }

    /// A box taken out of the inventory takes no new work from the next reload, as it takes none after a restart.
    // danger: stuck: jobs are sent to a box that was taken out, until fabd is restarted.
    #[test]
    fn a_box_the_inventory_drops_has_no_cores_until_it_is_named_again() {
        with_inventory(|svc, path| {
            let load = |rows: &str| {
                std::fs::write(path, format!("[[node]]\nhost = \"node-a\"\ncapabilities = {{ threads = 8 }}\n{rows}")).unwrap();
                ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).unwrap();
                let store = svc.store();
                let guard = store.lock().unwrap();
                ["node-a", "node-b"].map(|h| guard.snapshot().nodes[h].total_cores)
            };
            let b = "[[node]]\nhost = \"node-b\"\ncapabilities = { threads = 8 }\n";
            assert_eq!(load(b), [8, 8]);
            assert_eq!(load(&format!("{b}status = \"decommissioned\"\n").replace("capabilities", "#")), [8, 0], "decommissioned");
            assert_eq!(load(b), [8, 8], "named again");
            assert_eq!(load(""), [8, 0], "its rows are gone");
        });
    }

    // danger: stuck: an inventory file cut short takes every box from work at once.
    #[test]
    fn the_last_box_an_inventory_drops_has_no_cores_either() {
        with_inventory(|svc, path| {
            let load = |rows: &str| {
                std::fs::write(path, rows).unwrap();
                let said = ensure_inventory_nodes(path.parent().unwrap(), svc, Some(path)).err();
                (svc.store().lock().unwrap().snapshot().nodes["node-a"].total_cores, said)
            };
            let a = "[[node]]\nhost = \"node-a\"\ncapabilities = { threads = 8 }\n";
            assert_eq!(load(a), (8, None));
            for cut in ["", "[[node]]\n"] {
                let (cores, said) = load(cut);
                assert_eq!(cores, 8, "{cut:?}: the last good list stands");
                assert!(said.is_some_and(|s| s.contains("names no box")), "{cut:?}: and it is said");
            }
            assert_eq!(load(&format!("{a}status = \"decommissioned\"\n")), (0, None), "the only box is out");
            assert_eq!(load(a), (8, None), "named again");
        });
    }

    /// A node's row holds no cores, so a round before the inventory is read takes a retry's finish for one core and ends it
    /// FAILED, NO_VERDICT, though the node finishes it well inside its wall.
    #[test]
    fn no_round_judges_a_retry_before_its_node_has_its_cores() {
        let dir = std::env::temp_dir().join(format!("fab-rounds-wait-{}", hex_encode(&random_bytes::<6>().unwrap())));
        crate::sqlite_store::SqliteStore::initialize(&dir, "rounds").unwrap();
        let mut cfg = FabConfig::for_dir(&dir);
        cfg.local_fallback_enabled = false;
        let argv = vec!["cargo".to_owned(), "test".to_owned()];
        let job = {
            let svc = FabService::open(cfg.clone()).unwrap();
            svc.engine().stop_dispatch();
            {
                let store = svc.store();
                let mut guard = store.lock().unwrap();
                let snap = guard.snapshot_mut();
                snap.projects.insert("p".into(), serde_json::from_value(json!({"name": "p", "description": "", "created_ms": 0})).unwrap());
                snap.repos.insert("p/r".into(), serde_json::from_value(json!({"project": "p", "name": "r", "default_branch": "main", "created_ms": 0})).unwrap());
                guard.commit().unwrap();
            }
            let ask = json!({"project": "p", "repo": "r", "argv": argv, "min_cores": 1, "max_cores": 16, "run_now": false, "kind": "TEST", "wall_ms": 1_800_000});
            let job = svc.engine().submit_job("root", serde_json::from_value(ask).unwrap()).unwrap()["job"].as_str().unwrap().to_owned();
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            let snap = guard.snapshot_mut();
            snap.nodes.insert("node-a".into(), serde_json::from_value(json!({
                "host": "node-a", "total_cores": 16, "status": "online", "labels": {}, "last_seen_ms": crate::now_ms(),
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0, "executor": "local-process",
            })).unwrap());
            for _ in 0..2 {
                snap.wall_samples.push(serde_json::from_value(json!({"host": "node-a", "project": "p", "repo": "r", "actual_ms": 100_000,
                    "finished_ms": crate::now_ms(), "family": crate::kind_identity::family_of(&argv), "cores": 16})).unwrap());
            }
            let row = snap.jobs.get_mut(&job).unwrap();
            row.extra.insert("declared_wall_ms".into(), json!(1_800_000));
            row.extra.insert("wall_by_ms".into(), json!(crate::now_ms() + 900_000));
            row.extra.remove("last_reason");
            guard.commit().unwrap();
            job
        };
        let inventory = dir.join("inventory.toml");
        std::fs::write(&inventory, "[[node]]\nhost = \"node-a\"\ncapabilities = { threads = 16 }\n").unwrap();
        let svc = FabService::open_ready(cfg, |svc| {
            assert!(svc.dispatch.lock().unwrap().is_none() && svc.watchdog.lock().unwrap().is_none(), "a round before the nodes have their facts");
            ensure_inventory_nodes(&dir, svc, Some(&inventory)).map(drop).map_err(crate::FabError::internal)
        }).unwrap();
        assert!(svc.dispatch.lock().unwrap().is_some() && svc.watchdog.lock().unwrap().is_some());
        svc.engine().dispatch_queued().unwrap();
        let row = svc.engine().wait_job(&job, None, 0).unwrap();
        assert!(!row.extra.get("reason").and_then(Value::as_str).unwrap_or("").starts_with("NO_VERDICT"), "{:?} {:?}", row.state, row.extra);
        drop(svc);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_situational_reserve_holds_until_its_end() {
        let r = loaded(r#"{ threads = 4, ram_gb = 64, situational = { threads = 76, until = "2999-01-01T00:00:00Z", why = "gates fill the hot store" } }"#);
        assert_eq!(r, Ok((Some(64.0), Some(76))));
    }

    #[test]
    fn a_situational_reserve_past_its_end_reads_the_standing_reserve() {
        let r = loaded(r#"{ threads = 4, ram_gb = 64, situational = { threads = 76, ram_gb = 90, until = "2020-01-01T00:00:00Z", why = "gates fill the hot store" } }"#);
        assert_eq!(r, Ok((Some(64.0), Some(4))));
    }

    #[test]
    fn a_situational_reserve_without_an_end_or_a_reason_refuses_the_load() {
        let no_end = loaded(r#"{ threads = 4, situational = { threads = 76, why = "gates fill the hot store" } }"#);
        assert!(no_end.as_ref().is_err_and(|e| e.contains("needs an until")), "{no_end:?}");
        let no_why = loaded(r#"{ threads = 4, situational = { threads = 76, until = "2999-01-01T00:00:00Z" } }"#);
        assert!(no_why.as_ref().is_err_and(|e| e.contains("needs a why")), "{no_why:?}");
    }

    #[test]
    fn a_standing_reserve_reads_as_written() {
        assert_eq!(loaded("{ threads = 2, ram_gb = 8 }"), Ok((Some(8.0), Some(2))));
    }
}

#[cfg(test)]
mod capability_probe_inventory_tests {
    use super::*;

    fn spec(capabilities: Value) -> InventoryNodeSpec {
        InventoryNodeSpec {
            host: "box".into(), executor: "nodes".into(), node_root: None, threads: Some(8), catalog_speed_milli: None,
            ram_gb: None, disk_free_gb: None, tmp_tmpfs_mb: None, reserve: Default::default(), hot_dir: None,
            capabilities: Some(capabilities), volumes: None, login: None,
        }
    }

    #[test]
    fn inventory_never_states_a_probe_capability_and_a_reload_keeps_the_measured_one() {
        let mut node: crate::store::NodeRecord = serde_json::from_value(json!({
            "host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0,
            "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
        })).unwrap();
        refresh_from_inventory(&mut node, &spec(json!({"threads": 8, "probe": ["vm"]})));
        assert_eq!(crate::requirements::evidence(&node, "probe=vm"), crate::requirements::Evidence::Unknown,
            "an inventory-stated probe is no evidence: {:?}", node.extra.get("capabilities"));
        node.extra.insert("capabilities".into(), json!({"threads": 8, "probe": ["tool"]}));
        refresh_from_inventory(&mut node, &spec(json!({"threads": 8, "probe": ["vm"]})));
        assert_eq!(crate::requirements::evidence(&node, "probe=tool"), crate::requirements::Evidence::Supported);
        assert_eq!(crate::requirements::evidence(&node, "probe=vm"), crate::requirements::Evidence::Unsupported);
    }
}
