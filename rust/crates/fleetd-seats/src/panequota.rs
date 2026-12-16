//! A pane seat's CPU quota, set when fleet starts it (gen3 `fleetd/seats/panequota.py`, task/13587;
//! the 12-06 incident: Devin's TUI busy-loops at 94-95% of a core inside Orca's per-pty scope, whose
//! cpu.max reads "max", and meta set CPUQuota by hand after every relaunch).
//!
//! A seat a pane host starts runs in the host's own per-pty scope (`orca_pty_<daemon>_<n>.scope`
//! under `orca_ptys_<daemon>.slice`), never in an `agents-` slice, so no seat line reaches it.
//! `seats.pane_cpu_quota_pct` names a quota per harness family (`devin=60`; meta's 12-06 7:35am PT
//! ruling — gen3 shipped 25 and its live settings write moved it to 60). Right after a start,
//! [`after_start`] takes the pane's session leader (the pane row's `leader`, else nothing — the
//! record's `session_pid` at this point names the PREVIOUS generation, so the caller passes a
//! record with it stripped), resolves its `.scope` from `/proc/<pid>/cgroup` under
//! `seat_availability.cgroup_root`, proves the scope is that pane's alone — a `.scope`, and every
//! process in its subtree carrying the pane's `ORCA_TERMINAL_HANDLE` (gen3
//! `freezeverb._pid_targets`) — then sets `CPUQuota=<pct>%` through
//! `systemctl --user set-property --runtime` ([`systemctl`]), so nothing is left on disk once the
//! scope ends with its pane. A family with no word is never asked; a scope that will not prove is
//! named in the start's answer and left as it is. It never fails a start: every refusal is a line.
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
/// gen3 `procs.PANE_ENV` — the env every process a pane host starts carries naming its pane.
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
/// A word that is not `<family>=<1..10000>` names nothing (gen3 `panequota.quota_pct`).
pub fn quota_pct(settings: &dyn Settings, record: &Map<String, Value>) -> Option<u64> {
    let family = recipe::family_of(record)?.name;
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

/// `systemctl --user set-property --runtime <unit> <Property=value>...` for one unit: the one runtime
/// writer the pane slices and the tool scopes share (gen3 `boxweight.set_unit`). -> None, or why not set.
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

/// One start's quota answer: `Some(line)` when the record's family names a quota (set or refused),
/// `None` when it names none and nothing was asked (gen3 `panequota.after_start`). `pane` is asked
/// once per look (the host writes the pane's leader a moment after the create answers); `run` is the
/// `systemctl` writer, `sleep` the look gap — both injectable so a test never waits or asks systemd.
/// It never fails the start: every refusal is a line.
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

/// The cgroup v2 mount the pane's scope resolves under (gen3 `freezeverb._cgroup_root`):
/// `seat_availability.cgroup_root`, realpathed, `/sys/fs/cgroup` when the setting does not say.
fn cgroup_root(settings: &dyn Settings) -> PathBuf {
    let said = match settings.setting(CGROOT) {
        Lookup::Value(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => "/sys/fs/cgroup".to_owned(),
    };
    let path = PathBuf::from(said);
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// `[(unit, cgroup dir)]`: the pane-host `.scope`(s) the seat's own pids sit in (gen3
/// `freezeverb._pid_targets`). A pid-derived target is only ever a `.scope` — the pane host's
/// per-pty unit — never a `.slice` or `.service` ancestor, which would cap sibling panes or the
/// whole user manager. And every process anywhere inside that scope's subtree must carry
/// `pane_handle` (the pane's ORCA_TERMINAL_HANDLE), so a scope holding even one process outside the
/// pane is refused, never capped. An unreadable environ or cgroup is UNKNOWN, not absence.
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

/// The unified (v2) cgroup path of one process, or None when /proc will not say (gen3
/// `freezeverb._cgroup_path`).
fn cgroup_path(proc_root: &Path, pid: i64) -> Option<String> {
    // fail-open-allow: gen3 freezeverb._cgroup_path: an unreadable /proc cgroup is None (UNKNOWN), never an absent one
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

/// gen3 `freezeverb.UNIT` (`\\A[A-Za-z0-9:_.\\\\-]+\\.(scope|service)\\Z`): the unit-name alphabet.
fn unit_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'-'))
}

/// Every pid in the cgroup and below it (gen3 `freezeverb._procs`): unreadable folders and files are
/// skipped, exactly as `os.walk` + a failed open skips them.
fn scope_procs(cg: &Path) -> Vec<i64> {
    let mut out = Vec::new();
    let mut stack = vec![cg.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let procs = dir.join("cgroup.procs");
        // fail-open-allow: gen3 freezeverb._procs: an unreadable cgroup.procs holds no pids, as os.walk's failed open skips it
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

/// The `ORCA_TERMINAL_HANDLE` one process's environ carries, or None when /proc will not say (gen3
/// `procs.read_environ` + `PANE_ENV`): environ is NUL-separated `NAME=value` words.
fn environ_handle(proc_root: &Path, pid: i64) -> Option<String> {
    // fail-open-allow: gen3 procs.read_environ: an unreadable environ is None, which the custody proof reads as a foreign process, never as this pane's
    let bytes = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    for word in bytes.split(|b| *b == 0) {
        if let Some(value) = word.strip_prefix(format!("{PANE_ENV}=").as_bytes()) {
            return Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    None
}
