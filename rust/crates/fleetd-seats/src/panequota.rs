//! A pane seat's CPU quota, set when fleet starts it.
//!
//! Rollback: drop the family's word from `seats.pane_cpu_quota_pct` (the next start sets nothing); a
//! live scope keeps its quota until it ends or `systemctl --user set-property --runtime <scope>
//! CPUQuota=` clears it.

use crate::recipe::{self, Lookup, Settings};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `seats.pane_cpu_quota_pct` — the per-family `<family>=<percent>` words.
pub const SETTING: &str = "seats.pane_cpu_quota_pct";
/// `seat_availability.cgroup_root` — the cgroup v2 mount the pane's scope is resolved under.
pub const CGROOT: &str = "seat_availability.cgroup_root";
/// One `systemctl set-property` may take this long; the start's answer says so when it does not finish.
const SET_TIMEOUT: Duration = Duration::from_secs(10);
/// The host may record the pane's leader a moment after the create answers: looks this far apart.
const LOOKS: usize = 3;
const LOOK_GAP: Duration = Duration::from_millis(500);
const PANE_ENV: &str = "ORCA_TERMINAL_HANDLE";

/// The pane row a start just made, as much of it as the quota proof reads.
#[derive(Debug, Clone)]
pub struct PaneRef {
    /// The pane's handle — the value its processes' `ORCA_TERMINAL_HANDLE` carries.
    pub handle: String,
    /// The live pid leading the pane's pty session, when the host has named one.
    pub leader: Option<i64>,
}

/// The CPUQuota percent `seats.pane_cpu_quota_pct` names for this record's harness family, or None.
pub fn quota_pct(settings: &dyn Settings, record: &Map<String, Value>) -> Option<u64> {
    let family = recipe::program_row(record)?.name;
    let words = match settings.setting(SETTING) {
        Lookup::Value(Value::Array(words)) => words
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    for word in words {
        let (name, value) = {
            let mut it = word.splitn(2, '=');
            (it.next().unwrap_or("").trim().to_owned(), it.next())
        };
        let Some(value) = value else { continue };
        if name != family {
            continue;
        }
        return value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|pct| (1..=10000).contains(pct));
    }
    None
}

pub fn systemctl(argv: &[String]) -> Result<(), String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(argv.iter().skip(1)); // argv[0] is the program name, as `run` records it
    match fleetd_infra::child::bounded(&mut cmd, None, SET_TIMEOUT) {
        Ok(done) if done.ok() => Ok(()),
        Ok(done) => {
            let said = if done.err_text().trim().is_empty() {
                done.out_text()
            } else {
                done.err_text()
            };
            let said = said.trim();
            Err(if said.is_empty() {
                format!(
                    "exited {}",
                    done.code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "by a signal".to_owned())
                )
            } else {
                said.chars().take(200).collect()
            })
        }
        Err(err) => Err(format!("would not run: {err}")),
    }
}

pub fn after_start(
    settings: &dyn Settings,
    seat: &str,
    record: &Map<String, Value>,
    pane: &dyn Fn() -> Option<PaneRef>,
    proc_root: &Path,
    run: &dyn Fn(&[String]) -> Result<(), String>,
    sleep: &dyn Fn(Duration),
) -> Option<String> {
    let pct = quota_pct(settings, record)?;
    let root = cgroup_root(settings);
    let mut found: Option<(Vec<(String, PathBuf)>, String)> = None;
    for look in 0..LOOKS {
        let row = pane();
        let pid = row.as_ref().and_then(|r| r.leader).or_else(|| {
            record
                .get("session_pid")
                .and_then(Value::as_i64)
                .filter(|p| *p > 0)
        });
        if pid.is_none() && look + 1 < LOOKS {
            sleep(LOOK_GAP);
            continue;
        }
        let pids: Vec<i64> = pid.into_iter().collect();
        let handle = row
            .as_ref()
            .map(|r| r.handle.clone())
            .or_else(|| {
                record
                    .get("handle")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        match pid_targets(proc_root, &root, seat, &handle, &pids) {
            Ok(units) => {
                found = Some((units, String::new()));
                break;
            }
            Err(why) => {
                found = Some((Vec::new(), why));
                if look + 1 == LOOKS {
                    break;
                }
                sleep(LOOK_GAP);
            }
        }
    }
    let (units, why) = found.unwrap_or_else(|| (Vec::new(), "no pane row".to_owned()));
    if units.is_empty() {
        return Some(format!("  CPU QUOTA NOT SET ({SETTING} {pct}%): {why}"));
    }
    let failed: Vec<String> = units
        .iter()
        .filter_map(|(unit, _)| {
            let argv = vec![
                "systemctl".to_owned(),
                "--user".to_owned(),
                "set-property".to_owned(),
                "--runtime".to_owned(),
                unit.clone(),
                format!("CPUQuota={pct}%"),
            ];
            run(&argv).err().map(|err| format!("{unit}: {err}"))
        })
        .collect();
    if !failed.is_empty() {
        return Some(format!(
            "  CPU QUOTA NOT SET ({SETTING} {pct}%): {}",
            failed.join("; ")
        ));
    }
    Some(format!(
        "  CPU QUOTA {pct}% on {} ({SETTING})",
        units
            .iter()
            .map(|(unit, _)| unit.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

fn cgroup_root(settings: &dyn Settings) -> PathBuf {
    let said = match settings.setting(CGROOT) {
        Lookup::Value(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => "/sys/fs/cgroup".to_owned(),
    };
    let path = PathBuf::from(said);
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn pid_targets(
    proc_root: &Path,
    root: &Path,
    seat: &str,
    pane_handle: &str,
    pids: &[i64],
) -> Result<Vec<(String, PathBuf)>, String> {
    if pane_handle.is_empty() {
        return Err(
            "no pane handle evidence, so a pid's cgroup cannot be proven this pane's alone"
                .to_owned(),
        );
    }
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut wanted: Vec<i64> = pids.iter().copied().filter(|p| *p > 0).collect();
    wanted.sort_unstable();
    wanted.dedup();
    for pid in wanted {
        let Some(rel) = cgroup_path(proc_root, pid) else {
            return Err(format!(
                "process {pid}'s cgroup did not read; pane custody is UNKNOWN"
            ));
        };
        let cg = root.join(rel.trim_start_matches('/'));
        let cg = std::fs::canonicalize(&cg).unwrap_or(cg);
        if !cg.starts_with(root) {
            return Err(format!(
                "process {pid}'s cgroup {rel} is outside {}",
                root.display()
            ));
        }
        let base = cg
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        if !base.ends_with(".scope") || !unit_name(&base) {
            return Err(format!(
                "process {pid} sits in {base}, which is not one pane's .scope; capping it could hold processes that are not this seat's"
            ));
        }
        if seen.contains(&cg) {
            continue;
        }
        let members = scope_procs(&cg);
        if members.is_empty() {
            return Err(format!(
                "{} holds no process now; the seat moved before the quota was set",
                cg.display()
            ));
        }
        let mut foreign = Vec::new();
        for member in members {
            match environ_handle(proc_root, member) {
                Some(handle) if handle == pane_handle => {}
                _ => foreign.push(member),
            }
        }
        if !foreign.is_empty() {
            foreign.sort_unstable();
            let named = foreign
                .iter()
                .take(8)
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let plural = if foreign.len() > 1 { "es" } else { "" };
            return Err(format!(
                "{} holds process{plural} {named} without pane {pane_handle}'s handle; refusing to cap a scope that is not provably this pane's alone",
                cg.display()
            ));
        }
        seen.push(cg.clone());
        found.push((base, cg));
    }
    if found.is_empty() {
        return Err(format!("no live process of {seat} names a cgroup"));
    }
    Ok(found)
}

fn cgroup_path(proc_root: &Path, pid: i64) -> Option<String> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()?;
    for line in text.lines() {
        if let Some((_hier, path)) = line.split_once("::") {
            if path.starts_with('/') {
                return Some(path.to_owned());
            }
        }
    }
    None
}

fn unit_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'-'))
}

fn scope_procs(cg: &Path) -> Vec<i64> {
    let mut out = Vec::new();
    let mut stack = vec![cg.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let procs = dir.join("cgroup.procs");
        if let Ok(text) = std::fs::read_to_string(&procs) {
            out.extend(
                text.split_whitespace()
                    .filter_map(|w| w.parse::<i64>().ok()),
            );
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    stack.push(entry.path());
                }
            }
        }
    }
    out
}

fn environ_handle(proc_root: &Path, pid: i64) -> Option<String> {
    let bytes = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    for word in bytes.split(|b| *b == 0) {
        if let Some(value) = word.strip_prefix(format!("{PANE_ENV}=").as_bytes()) {
            return Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    None
}
