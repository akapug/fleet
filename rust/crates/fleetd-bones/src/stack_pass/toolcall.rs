//! What the hub look tells the seat of a tool call about that call's memory line (`box_weight.tool_memory_high_mb`):
//! that the call stands at it, and that a line somebody changed by hand was put back.
//!
//! memory.high never kills: a call whose own memory passes it is held in reclaim, without a word, for as long as it
//! lives. The `tool-weigh` duty speaks only of a scope that is OFF its line and only to the journal, its owner
//! being fleet itself. Each word here goes to the seat whose slice holds the scope, through the stack wake, once
//! per scope.

use super::look::{text, Roots};
use super::{PropValue, ToolScopeReading};
use std::collections::BTreeMap;
use std::path::Path;

/// Percent of the memory line a scope must hold for its stall to be that line's and not a slice's above it.
pub const AT_LINE_PCT: u64 = 90;

#[derive(Clone, Debug, PartialEq)]
pub struct CallSettings {
    /// The memory.pressure `full` percent from which a call stands (20%). 0: nobody is told.
    pub pct: f64,
    /// How long it must stand before its seat is told (300 s).
    pub held_s: f64,
    /// `stack.look_s`: the first look that reads a stall comes up to one look after it began.
    pub look_s: f64,
}

/// One scope's marks over the looks. In memory only: the page's key holds it to one after a restart.
#[derive(Clone, Debug, Default)]
pub struct CallMark {
    /// The wanted line the scope was last read on.
    line: Option<u64>,
    /// What it was changed to by hand while the wanted line stayed the same.
    changed: Option<String>,
    since: Option<f64>,
    told_stands: bool,
    told_back: bool,
}

/// One thing to tell a call's seat.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub step: &'static str,
    pub scope: String,
    pub path: String,
    pub text: String,
}

/// The `full` stall percent of each scope that sits at the wanted line: the higher of its 10 s and 60 s averages.
pub fn stalls(tools: &[ToolScopeReading], want: Option<u64>) -> BTreeMap<String, f64> {
    let Some(want) = want else { return BTreeMap::new() };
    let read = |t: &ToolScopeReading| {
        let dir = Path::new(&t.path);
        let held: u64 = text(&dir.join("memory.current"))?.trim().parse().ok()?;
        if held < want / 100 * AT_LINE_PCT {
            return None;
        }
        full_pct(&text(&dir.join("memory.pressure"))?)
    };
    tools
        .iter()
        .filter(|t| t.high == PropValue::Num(want))
        .filter_map(|t| Some((t.name.clone(), read(t)?)))
        .collect()
}

/// The `full` stall percent of one `memory.pressure`: the higher of its `avg10=` and `avg60=`.
pub fn full_pct(psi: &str) -> Option<f64> {
    let full = psi.lines().find_map(|l| l.strip_prefix("full "))?;
    let of = |key: &str| full.split_whitespace().find_map(|w| w.strip_prefix(key)?.parse::<f64>().ok());
    Some(of("avg10=")?.max(of("avg60=")?))
}

/// What this look has to tell, each once per scope.
pub fn words(
    marks: &mut BTreeMap<String, CallMark>,
    tools: &[ToolScopeReading],
    stalls: &BTreeMap<String, f64>,
    want: Option<u64>,
    s: &CallSettings,
    now: f64,
) -> Vec<Word> {
    marks.retain(|name, _| tools.iter().any(|t| t.name == *name));
    let Some(want) = want else { return Vec::new() };
    let mb = want >> 20;
    let mut out = Vec::new();
    for t in tools {
        let mark = marks.entry(t.name.clone()).or_default();
        let mut say = |step, text: String| out.push(Word { step, scope: t.name.clone(), path: t.path.clone(), text });
        // The setting itself moved: nobody changed this scope by hand.
        if mark.line.is_some_and(|line| line != want) {
            (mark.line, mark.changed) = (None, None);
        }
        match &t.high {
            PropValue::Num(n) if *n == want => {
                mark.line = Some(want);
                if let Some(was) = mark.changed.take().filter(|_| !mark.told_back) {
                    mark.told_back = true;
                    say("put-back", format!(
                        "the memory line of your tool call {} was changed by hand to {was} and fleet put it back to {mb} MB: \
                         a tool call's line is the setting box_weight.tool_memory_high_mb, and a hand-set one does not hold. {}",
                        t.name, way_on(mb)
                    ));
                }
            }
            PropValue::Num(n) if mark.line.is_some() => mark.changed = Some(format!("{} MB", n >> 20)),
            PropValue::Max if mark.line.is_some() => mark.changed = Some("no limit".into()),
            _ => {}
        }
        let Some(pct) = stalls.get(&t.name).filter(|pct| s.pct > 0.0 && **pct >= s.pct) else {
            mark.since = None;
            continue;
        };
        let since = *mark.since.get_or_insert(now);
        if !mark.told_stands && now - since + s.look_s >= s.held_s {
            mark.told_stands = true;
            say("stands", format!(
                "your tool call {} stands at its memory limit of {mb} MB: its processes wait for memory {pct:.0} % \
                 of the time, for {:.0} minutes now. The limit never kills it, so it can stand for hours. {}",
                t.name, (s.held_s / 60.0).max(1.0), way_on(mb)
            ));
        }
    }
    out
}

fn way_on(mb: u64) -> String {
    format!(
        "Work that needs more: stop it and run it as a fab job, `fab test --repo DIR --memory-gb N -- CMD`; if it must run on \
         this machine, `fleet settings set box_weight.tool_memory_high_mb {} --until 2h --because WHY` (every tool call gets \
         it, a running one at the next look)",
        mb * 4
    )
}

/// The biggest process of a scope as one line, so the seat knows which of its calls this is.
pub fn runs(roots: &Roots, path: &str) -> Option<String> {
    let pids = text(&Path::new(path).join("cgroup.procs"))?;
    let rss = |pid: u64| -> Option<u64> {
        let statm = text(&roots.proc.join(pid.to_string()).join("statm"))?;
        statm.split_whitespace().nth(1)?.parse().ok()
    };
    let pid = pids.lines().filter_map(|p| p.trim().parse().ok()).max_by_key(|pid| rss(*pid))?;
    Some(format!("pid {pid} `{}`", super::births::seat_argv(&roots.proc, pid)?))
}

/// The seat whose slice holds the scope: the nearest slice above it that `seat_of` names.
pub fn seat(path: &str, seat_of: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    path.rsplit('/').filter(|part| part.ends_with(".slice")).find_map(seat_of)
}

pub fn word_owner(
    hook_state_root: Option<&Path>,
    proc_root: &Path,
    path: &str,
    scope: &str,
    seat_of: &dyn Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    let agent = hook_state_root.and_then(|root| call_agent_id(root, proc_root, scope));
    let owner = process_seat(proc_root, scope, seat_of).or_else(|| seat(path, seat_of));
    (owner, agent)
}

/// The seat of the process that made a call: the nearest slice above it in `/proc/<PID>/cgroup` that `seat_of` names,
/// or None when the call's process is gone or unreadable, which leaves the scope's slice to answer.
pub fn process_seat(proc_root: &Path, scope: &str, seat_of: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let pid = scope.strip_prefix("fleet-call-")?.split_once('-')?.0.parse::<u32>().ok()?;
    let (raw, _) = fleetd_infra::fs::read_no_follow(&proc_root.join(pid.to_string()).join("cgroup"), 4096, false).ok()?;
    seat(String::from_utf8_lossy(&raw).trim(), seat_of)
}

pub fn call_agent_id(hook_state_root: &Path, proc_root: &Path, scope: &str) -> Option<String> {
    let inner = scope.strip_prefix("fleet-call-")?.strip_suffix(".scope")?;
    let (pid_str, nonce_str) = inner.split_once('-')?;
    let pid: u32 = pid_str.parse().ok()?;
    let nonce: u32 = nonce_str.parse().ok()?;
    if pid == 0 {
        return None;
    }
    let scripts = hook_state_root.join(".state").join("hub-cost").join("scripts");
    let pending = hook_state_root.join(".state").join("hubcost").join("pending");
    let cmdline = proc_root.join(pid.to_string()).join("cmdline");
    let (raw, _) = fleetd_infra::fs::read_no_follow(&cmdline, 8192, false).ok()?;
    let argv: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let listed = std::fs::read_dir(&scripts).ok()?;
    for entry in listed.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".sh") else { continue };
        if !is_safe_id(id) || crc32_utf8(id) & 0x0fff_ffff != nonce {
            continue;
        }
        let expected = scripts.join(format!("{id}.sh"));
        let expected = expected.as_os_str().as_encoded_bytes();
        let runs_this = argv.get(1).is_some_and(|a| *a == expected) || argv.get(2).is_some_and(|a| *a == expected);
        if !runs_this {
            continue;
        }
        let record = pending.join(format!("{id}.json"));
        let bytes = fleetd_infra::fs::read_head(&record, 1 << 16).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let agent = value.get("agent_id")?.as_str()?.trim();
        if agent.is_empty() {
            return None;
        }
        return Some(agent.to_owned());
    }
    None
}

fn is_safe_id(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains("..")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn crc32_utf8(s: &str) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in s.as_bytes() {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{PropValue, ToolScopeReading};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A tree of its own under the process id, so two tests of one run never share a folder.
    fn tree(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir()
            .join(format!("g5-toolcall-{}-{}-{}", name, std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Plants one call of `agent` ("" writes none, the seat's own call): the trap script its nonce names, the pending
    /// record beside it, and the /proc cmdline and cgroup of the pid that runs it — the slice the process that MADE
    /// the call really runs in, which need not be the slice the scope's path reports. Returns the scope.
    fn plant_call(root: &Path, proc: &Path, pid: u32, tool_use_id: &str, agent: &str, proc_slice: &str) -> String {
        let scope = format!("fleet-call-{pid}-{}.scope", crc32_utf8(tool_use_id) & 0x0fff_ffff);
        let scripts = root.join(".state/hub-cost/scripts");
        let pending = root.join(".state/hubcost/pending");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(&pending).unwrap();
        let script = scripts.join(format!("{tool_use_id}.sh"));
        std::fs::write(&script, "#!/bin/bash\n").unwrap();
        let mut record = serde_json::json!({"tool_use_id": tool_use_id, "recorded_at": "2026-12-30T00:00:00Z"});
        if !agent.is_empty() {
            record["agent_id"] = serde_json::json!(agent);
        }
        std::fs::write(pending.join(format!("{tool_use_id}.json")), record.to_string()).unwrap();
        let pid_dir = proc.join(pid.to_string());
        std::fs::create_dir_all(&pid_dir).unwrap();
        let mut cmdline: Vec<u8> = b"bash\0".to_vec();
        cmdline.extend_from_slice(script.as_os_str().as_encoded_bytes());
        cmdline.extend_from_slice(&[0u8, b't', b'r', b'u', b'e', 0]);
        std::fs::write(pid_dir.join("cmdline"), cmdline).unwrap();
        let here = format!("0::/agents.slice/{proc_slice}/{scope}\n");
        std::fs::write(pid_dir.join("cgroup"), here).unwrap();
        scope
    }

    /// The seat bar's resolver over two made slices: each is named, so a cgroup path says which seat its processes run in.
    fn seat_of_two_slices(unit: &str) -> Option<String> {
        ["agents-seat_a.slice", "agents-seat_b.slice"]
            .iter()
            .find(|one| *one == &unit)
            .map(|_| unit.strip_prefix("agents-").unwrap_or(unit).strip_suffix(".slice").unwrap_or(unit).replace('_', "-"))
    }

    #[test]
    fn a_call_under_another_agents_slice_is_told_to_the_seat_that_made_it_with_the_helper_named_beside_it() {
        let root = tree("another-slice");
        let proc = root.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        // The call runs in the seat that made it (`agents-seat_b.slice`); the scope's path sits in a sibling's slice.
        let scope = plant_call(&root, &proc, 4242, "toolu_case_b", "helper-ab1140a2b4cdef3fc", "agents-seat_b.slice");
        let path = format!("/sys/fs/cgroup/user.slice/agents.slice/agents-seat_a.slice/{scope}");
        let (owner, agent) = word_owner(Some(&root), &proc, &path, &scope, &seat_of_two_slices);
        assert_eq!(
            (owner.as_deref(), agent.as_deref()),
            (Some("seat-b"), Some("helper-ab1140a2b4cdef3fc")),
            "the paged name is the seat that made the call and the helper is named beside it, never instead of it"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The hard keep: a call whose record holds no agent — the seat's own call — is told to its seat with no helper
    /// named beside it.
    #[test]
    fn a_call_whose_record_names_no_agent_goes_to_its_seat_with_no_helper_named() {
        let root = tree("no-agent");
        let proc = root.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        let scope = plant_call(&root, &proc, 4243, "toolu_case_seat", "", "agents-seat_a.slice");
        let path = format!("/sys/fs/cgroup/user.slice/agents.slice/agents-seat_a.slice/{scope}");
        let (owner, agent) = word_owner(Some(&root), &proc, &path, &scope, &seat_of_two_slices);
        assert_eq!((owner.as_deref(), agent), (Some("seat-a"), None), "no agent in the record names no helper beside it");
        std::fs::remove_dir_all(&root).ok();
    }

    /// The hard keep, other half: a call nobody read a record for, and one whose process is gone before the look (its
    /// /proc folder holds no cgroup to read), both go by their slice as today — the process seat is read in preference
    /// to the slice, never instead of it.
    #[test]
    fn a_call_with_no_record_or_no_process_goes_by_its_slice_as_today() {
        let path = "/sys/fs/cgroup/user.slice/agents.slice/agents-seat_a.slice/fleet-call-9-1.scope";
        let (owner, agent) = word_owner(None, Path::new("/proc"), path, "fleet-call-9-1.scope", &seat_of_two_slices);
        assert_eq!((owner.as_deref(), agent), (Some("seat-a"), None), "no record: the slice is the whole answer");
        let gone = Path::new("/proc").join("nowhere-that-is-not");
        let (owner, _) = word_owner(None, &gone, path, "fleet-call-9-1.scope", &seat_of_two_slices);
        assert_eq!(owner.as_deref(), Some("seat-a"), "a process gone before the look leaves the slice to answer");
    }

    /// The hard keep, third half: a scope in no slice `seat_of` names and with no record names nobody, and the look
    /// then falls to the hub seat as today.
    #[test]
    fn a_call_in_an_unnamed_slice_with_no_record_names_nobody() {
        let scope = "fleet-call-9-3.scope";
        let path = "/sys/fs/cgroup/user.slice/agents.slice/orca_pty_x_1.scope/fleet-call-9-3.scope";
        let (owner, agent) = word_owner(None, Path::new("/proc"), path, scope, &seat_of_two_slices);
        assert_eq!(owner, None, "no slice and no record: nobody, and the look's hub fallback stands");
        assert_eq!(agent, None, "and no helper beside it");
    }

    /// The hard keep, fourth half: one notice per scope. A scope that stands is said once, however many looks pass.
    #[test]
    fn a_scope_that_stands_is_told_once() {
        let want = 512u64 << 20;
        let tools = [ToolScopeReading { name: "fleet-call-9-4.scope".into(), path: "/x".into(), high: PropValue::Num(want), io: PropValue::Max }];
        let stalled = BTreeMap::from([("fleet-call-9-4.scope".to_string(), 40.0)]);
        let s = CallSettings { pct: 20.0, held_s: 300.0, look_s: 60.0 };
        let mut marks: BTreeMap<String, CallMark> = BTreeMap::new();
        words(&mut marks, &tools, &stalled, Some(want), &s, 1_000.0); // the look that began the hold
        let told = words(&mut marks, &tools, &stalled, Some(want), &s, 1_000.0 + s.held_s);
        assert_eq!(told.iter().filter(|w| w.step == "stands").count(), 1, "the first look past the hold tells it");
        let later = words(&mut marks, &tools, &stalled, Some(want), &s, 1_000.0 + s.held_s * 4.0);
        assert!(
            later.iter().all(|w| w.step != "stands"),
            "a second look told the same scope again: one notice per scope"
        );
    }
}
