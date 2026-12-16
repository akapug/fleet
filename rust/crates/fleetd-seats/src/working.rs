//! Work in flight after a seat's own hooks recorded its turn end: the signals a turn end does not stop.
//!
//! THE CLASS (meta 8f6bc073, the hub's G4 991efc3e, 12-11): `fleet seat state` read a seat "Listening - between turns"
//! while it worked. Its hook record dated a turn end after its last main-chain call, and nothing else was asked: its
//! transcript and its hooks had written 108 s before, and its subagents and fab jobs were live. A closer that trusts that
//! reading cuts the work in flight. A seat is between turns only when every one of these holds; the first that does not
//! names the reading's reason:
//!
//! 1. its transcript's newest main-chain record ends a turn, or is dated before the hook turn end (gen3 fleetd/bones/live.py `_endings`, 602: one tail read per
//!    transcript change, keyed by its (mtime_ns, size), here held for the process in [`ENDINGS`]). A Stop hook that blocks
//!    keeps the turn going after the hook record's turn end; the transcript's `tool_use` ending shows it.
//! 2. no hook call of its session (its own or a subagent's, `helper-call-at`) and no subagent transcript was written after
//!    its turn end, within `seats.working_write_s`. The main transcript's own mtime is no signal: an idle session writes
//!    bookkeeping to it (`away_summary`, `queue-operation`, `ai-title`); its ending is the signal.
//! 3. no request is open at its proxy port (gen3 fleetd/bones/seatwake.py `_proxy_ready`, 486: the kernel's TCP table holds
//!    no open connection at the port), read here as the seat's own process's sockets ESTABLISHED to that port, so a proxy
//!    other seats ride never counts their requests as its.
//! 4. no live tool process of its own runs that is not its waiter: its process's descendants (the kernel's
//!    `task/<tid>/children` lists) holding a Claude Code tool shell (its shell snapshot) or a hub-cost wrapper, a tree that runs
//!    a `fleet chat wait` excepted. A background shell, a fab client, a subagent's tool call: each is one of these.
//!
//! The one reader: [`crate::gather::session_hook_turn`] answers [`WORKING`] for a hook turn end with work in flight, and
//! [`crate::gather::LiveReads::turn`] (the walk and duty 2's facts, so `fleet seat state`, `fleet seat close`, the boards)
//! reads it as a turn in flight (`TURN_MID`, Working) with the signal named. Relaunch's resume, the rest door, goal-rearm,
//! the owner pause's freeze and the model switch read the same word and treat it as not ended.
//!
//! COST: per hook-ended seat, the hook record already read, one stat of the transcript (its tail read again only when it
//! changed), one directory listing of its subagents, and, for its live process, its fds and TCP table when it rides a
//! proxy plus its descendants' children lists and cmdlines. No /proc-wide walk.

use crate::pytext::clip;
use fleetd_infra::time::state_age as age;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The hook word a turn end with work in flight reads (beside gen3's BUSY, IDLE, ERRORED): not ended, for every closer.
pub const WORKING: &str = "WORKING";
/// The setting: how recent a hook call or a subagent transcript write after the turn end must be to read as work.
pub const WORKING_WRITE_S: &str = "seats.working_write_s";
/// Its shipped default (rust/crates/fleetd-store/src/settings/shipped_fleet.json), for a reader whose settings lack it.
pub const WORKING_WRITE_DEFAULT_S: f64 = 300.0;
/// How a WORKING reason starts, so the state's reason names the signal ([`crate::state::Facts::classify`]).
pub const LEAD: &str = "work in flight after its turn ended";

/// The bars one read is judged by.
#[derive(Clone, Copy, Debug)]
pub struct Bars {
    pub write_s: f64,
    pub tail_bytes: u64,
}

/// Why the seat's session still works after its hook turn end at `ended`, or None when every signal holds still.
/// `record` is the seat's record (config_home, session_pid and its identity, harness, proxy directory); `proc_root` is
/// `/proc` (a test's fake tree).
pub fn in_flight(global: &Path, proc_root: &Path, record: &Map<String, Value>, session: &str, ended: f64, now: f64, bars: Bars) -> Option<String> {
    in_flight_with_counters(global, proc_root, record, session, ended, now, bars, None)
}

/// Same as [`in_flight`], reusing caller-loaded hook `counters` when already read so `hook_word`
/// never reads and parses `counters.json` twice per idle seat.
#[allow(clippy::too_many_arguments)]
pub(crate) fn in_flight_with_counters(
    global: &Path,
    proc_root: &Path,
    record: &Map<String, Value>,
    session: &str,
    ended: f64,
    now: f64,
    bars: Bars,
    preloaded_counters: Option<&Map<String, Value>>,
) -> Option<String> {
    let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty());
    let transcript = home.and_then(|h| crate::facts::newest_transcript(h, session));
    if let Some(path) = &transcript {
        // Only a mid-turn record dated after the turn end: a fold or a resume writes a prompt or a tool result the seat
        // never answers, and such a record is older than the turn end its hooks recorded since.
        if let Some(Ending::Mid(what, Some(at))) = ending(path, bars.tail_bytes) {
            if at > ended {
                return Some(format!("its transcript's newest record, {} ago, is mid-turn ({what})", age((now - at).max(0.0))));
            }
        }
    }
    if bars.write_s > 0.0 {
        if let Some(why) = hook_call_after(global, session, ended, now, bars.write_s, preloaded_counters) {
            return Some(why);
        }
        if let Some(why) = transcript.as_deref().and_then(|p| subagent_write_after(p, ended, now, bars.write_s)) {
            return Some(why);
        }
    }
    let pid = live_pid(proc_root, record)?;
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
        if let Some(port) = crate::proxy::proxy_port(record).filter(|p| (1..=65535).contains(p)) {
            let open = open_requests(proc_root, pid, port as u16);
            if open > 0 {
                return Some(format!("{open} request(s) of its process are open at its proxy port {port}"));
            }
        }
    }
    tool_process(proc_root, pid).map(|(child, head)| format!("a live tool process of its own runs (pid {child}: {head})"))
}

// -- 1. the transcript's ending (gen3 live.py _endings) ------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Ending {
    Ended,
    /// What the record is, and its own timestamp (None when it carries none that reads).
    Mid(String, Option<f64>),
}

type Stamp = (i64, i64, u64);
type EndingMemo = HashMap<PathBuf, (Stamp, Option<Ending>)>;
/// gen3 `_endings`: transcript -> ((mtime s, mtime ns, size), ending), read again only when the file changed.
static ENDINGS: OnceLock<Mutex<EndingMemo>> = OnceLock::new();
/// The most transcripts held; past it the memo starts over (a seat's transcript changes per session, so it only grows).
const ENDINGS_MAX: usize = 4096;

/// The ending of the transcript at `path`, or None when its tail holds no main-chain record that decides one.
pub fn ending(path: &Path, tail_bytes: u64) -> Option<Ending> {
    let st = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())?;
    let stamp = (st.mtime(), st.mtime_nsec(), st.size());
    let memo = ENDINGS.get_or_init(Mutex::default);
    if let Some((held, got)) = memo.lock().ok()?.get(path) {
        if *held == stamp {
            return got.clone();
        }
    }
    let got = main_ending(&crate::gather::tail_lines(path, tail_bytes)?);
    let mut held = memo.lock().ok()?;
    if held.len() >= ENDINGS_MAX {
        held.clear();
    }
    held.insert(path.to_path_buf(), (stamp, got.clone()));
    got
}

/// The newest main-chain record that decides: an assistant message's stop reason (end_turn, stop_sequence, max_tokens,
/// refusal or an API error end a turn; tool_use or another reason is mid-turn; none decides nothing), a user record (a tool result or a prompt opens
/// work; an interruption notice ends it), Claude Code's own turn-end records (stop_hook_summary, turn_duration,
/// away_summary). A sidechain, meta, local-command or compact-summary record, an attachment and every bookkeeping type
/// (queue-operation, file-history-snapshot, ...) decide nothing.
pub fn main_ending(lines: &[String]) -> Option<Ending> {
    for line in lines.iter().rev() {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
        let flag = |k: &str| rec.get(k).and_then(Value::as_bool).unwrap_or(false);
        let at = rec.get("timestamp").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
        if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") {
            continue;
        }
        match rec.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if flag("isApiErrorMessage") {
                    return Some(Ending::Ended);
                }
                let message = rec.get("message");
                return match message.and_then(|m| m.get("stop_reason")).and_then(Value::as_str) {
                    Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal") => Some(Ending::Ended),
                    Some("tool_use") => Some(Ending::Mid(format!("a tool call{}", tool_names(message)), at)),
                    Some(other) => Some(Ending::Mid(format!("an assistant message that stopped on {other}"), at)),
                    // Measured 12-12 over 12 seats' transcripts (~6000 main-chain assistant records): Claude Code writes
                    // each record with its message's final stop reason; one without it decides nothing.
                    None => continue,
                };
            }
            Some("user") => {
                let content = rec.get("message").and_then(|m| m.get("content"));
                let text = match content {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(blocks)) => {
                        if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                            return Some(Ending::Mid("a tool result the model has not answered".to_owned(), at));
                        }
                        blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" ")
                    }
                    _ => String::new(),
                };
                let text = text.trim_start();
                if text.starts_with("[Request interrupted") {
                    return Some(Ending::Ended);
                }
                if text.starts_with("<local-command-") || text.starts_with("<command-name>") || text.starts_with("<command-message>") {
                    continue;
                }
                return Some(Ending::Mid("a prompt the model has not answered".to_owned(), at));
            }
            Some("system") => match rec.get("subtype").and_then(Value::as_str) {
                Some("stop_hook_summary" | "turn_duration" | "away_summary") => return Some(Ending::Ended),
                _ => continue,
            },
            _ => continue,
        }
    }
    None
}

fn tool_names(message: Option<&Value>) -> String {
    let names: Vec<&str> = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).filter_map(|b| b.get("name").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    if names.is_empty() { String::new() } else { format!(": {}", names.join(", ")) }
}

// -- 2. writes after the turn end ------------------------------------------------------------------------------------

/// A hook call of the session (its own `call-at` or a subagent's `helper-call-at`) after its turn end and within `window`.
fn hook_call_after(
    global: &Path,
    session: &str,
    ended: f64,
    now: f64,
    window: f64,
    preloaded_counters: Option<&Map<String, Value>>,
) -> Option<String> {
    let owned;
    let counters = match preloaded_counters {
        Some(c) => c,
        None => {
            owned = crate::gather::hook_record(global, Some(session)).0?;
            &owned
        }
    };
    let at = |key: &str| counters.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|t| *t <= now + 60.0);
    [("call-at", "its own"), ("helper-call-at", "a subagent's")]
        .into_iter()
        .filter_map(|(key, whose)| at(key).map(|t| (t, whose)))
        .filter(|(t, _)| *t > ended && now - *t <= window)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(t, whose)| format!("its hooks saw {whose} call {} ago, after its turn end ({WORKING_WRITE_S} {})", age((now - t).max(0.0)), window as i64))
}

/// A subagent transcript (`<project>/<session>/subagents/*.jsonl`) written after the turn end and within `window`.
fn subagent_write_after(transcript: &Path, ended: f64, now: f64, window: f64) -> Option<String> {
    let folder = transcript.with_extension("").join("subagents");
    let mut newest: Option<(f64, String)> = None;
    for entry in std::fs::read_dir(&folder).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(st) = entry.metadata() else { continue };
        let at = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
        if newest.as_ref().is_none_or(|(best, _)| at > *best) {
            newest = Some((at, name));
        }
    }
    let (at, name) = newest?;
    (at > ended && now - at <= window).then(|| format!("its subagent transcript {name} was written {} ago, after its turn end ({WORKING_WRITE_S} {})", age((now - at).max(0.0)), window as i64))
}

// -- a pane-read seat (a vendor CLI: pi, Devin, OpenCode) ---------------------------------------------------------

/// Why a seat whose turn is read from its pane (crate::gather::LiveReads::turn's driver branch) is working although its
/// pane says quiet or stalled, or None. `chat_seen` (the seat's chat presence beat: a post, a delivered read) is asked only
/// for a stall, since an idle seat's waiter reads chat too: a seat that just posted is not stuck (coordinator 12-12, meta
/// ae0d071a: fleet-rebuild-qwen, pi, read Stuck from 05:45:53Z by its redrawing pane while it posted at 06:12Z and held a
/// fab rerun). Then its pi ledger's last model call (`<seat dir>/pi/pi-local-ledger.jsonl`), and a live tool process
/// under its recorded process, else under its pane's leader. A hook tool shell (`hub-cost/scripts/`, under pi's
/// `bash_cap.py`) is one too.
pub fn pane_in_flight(global: &Path, proc_root: &Path, record: &Map<String, Value>, leader: Option<i64>, chat_seen: Option<f64>, now: f64, window: f64) -> Option<String> {
    if window > 0.0 {
        if let Some(at) = chat_seen.filter(|at| *at <= now + 60.0 && now - *at <= window) {
            return Some(format!("it was active in chat {} ago ({WORKING_WRITE_S} {})", age((now - at).max(0.0)), window as i64));
        }
        let seat = record.get("seat").and_then(Value::as_str).filter(|s| crate::record::valid_name(s));
        let dir = record.get("directory").and_then(Value::as_str).filter(|d| !d.is_empty()).map(PathBuf::from)
            .or_else(|| seat.map(|s| global.join("seats").join(s)));
        let ledger = dir.map(|d| d.join("pi").join("pi-local-ledger.jsonl"));
        if let Some((ledger, st)) = ledger.and_then(|l| std::fs::metadata(&l).ok().map(|st| (l, st))) {
            let at = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
            if now - at <= window && !pi_turn_ended(&ledger) {
                return Some(format!("its pi ledger recorded a model call {} ago ({WORKING_WRITE_S} {})", age((now - at).max(0.0)), window as i64));
            }
        }
    }
    let pid = live_pid(proc_root, record).or_else(|| leader.filter(|l| *l > 1 && proc_root.join(l.to_string()).is_dir()))?;
    tool_process(proc_root, pid).map(|(child, head)| format!("a live tool process of its own runs (pid {child}: {head})"))
}

/// The tail of a pi ledger one look reads. Its longest row of 3,938 was 5.7 KB (12-16).
const PI_LEDGER_TAIL_BYTES: u64 = 64 * 1024;

/// Whether the newest record of a pi ledger that decides is its turn's end: a `Stop` hook that held nothing. The turn end is
/// itself a ledger write, so the file's age alone read every end as a model call for `seats.working_write_s` (12-16: a
/// relaunch queued to fleet-rebuild-qwen's turn end missed ends that sat 87 s and 70 s). A model call, a tool call or a
/// prompt opens or continues a turn; its waiter, a background exit and a notice decide nothing. A tail that names none is
/// not proven ended, and the caller reads the file's age.
fn pi_turn_ended(ledger: &Path) -> bool {
    let lines = crate::gather::tail_lines(ledger, PI_LEDGER_TAIL_BYTES).unwrap_or_default();
    lines.iter().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find_map(|r| {
        match (r.get("ev").and_then(Value::as_str)?, r.get("event").and_then(Value::as_str)) {
            ("request" | "response", _) => Some(false),
            ("hook", Some("Stop")) => Some(!crate::pytext::py_truthy(r.get("blocked"))),
            ("hook", Some("UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure")) => Some(false),
            _ => None,
        }
    }) == Some(true)
}

/// The chat presence beats under a chat dir (fleetd-chat `touch_seen`: `<chat>/state/seen/.seen.<key>`, then the legacy
/// `<chat>/.seen.<key>`), for a reader that holds no chat store (duty 2's facts pass).
pub struct BeatChat(pub PathBuf);

impl crate::gather::ChatReads for BeatChat {
    fn roster(&self) -> Result<Map<String, Value>, String> {
        Err("this reader holds no roster".to_owned())
    }
    fn last_seen(&self, seat: &str, _row: &Map<String, Value>) -> Result<Option<f64>, String> {
        let key = crate::gather::seat_key(seat);
        let mut best: Option<f64> = None;
        for beat in [self.0.join("state").join("seen").join(format!(".seen.{key}")), self.0.join(format!(".seen.{key}"))] {
            match std::fs::metadata(&beat) {
                Ok(st) => best = Some(best.unwrap_or(0.0).max(st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("presence beat {} would not stat: {e}", beat.display())),
            }
        }
        Ok(best)
    }
}

// -- 3 and 4. its live process ----------------------------------------------------------------------------------------

/// The seat's recorded process when it is still that process (its pid and start identity), else None.
fn live_pid(proc_root: &Path, record: &Map<String, Value>) -> Option<i64> {
    let pid = record.get("session_pid").filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|p| *p > 0)?;
    let identity = record.get("session_pid_identity").and_then(Value::as_str);
    (crate::lifecycle::alive(&crate::lifecycle::RealStat::at(proc_root), pid, identity) == Some(true)).then_some(pid)
}

/// Short-lived per-thread snapshot of ESTABLISHED `(remote_port, inode)` pairs from `/proc/<pid>/net/{tcp,tcp6}`,
/// keyed by `(proc_root, ns/net target)`. Within a single census pass (~20-70 ms across all proxy seats), seats
/// sharing a Linux network namespace reuse the first read instead of re-reading ~134 KB of procfs per seat.
/// Fake `/proc` trees without `ns/net` bypass the snapshot and read directly.
struct NetTcpSnap {
    proc_root: PathBuf,
    net_ns: std::ffi::OsString,
    at: std::time::Instant,
    established: Vec<(u16, u64)>,
}

const NET_TCP_SNAP_TTL: std::time::Duration = std::time::Duration::from_millis(500);

static NET_TCP_SNAP: OnceLock<Mutex<Option<NetTcpSnap>>> = OnceLock::new();

pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let r = Reading::new("seats.working.net_tcp_snap", "working.rs:NET_TCP_SNAP", "established tcp snapshot")
        .bound(1)
        .bound_bytes(1 << 20);
    vec![match NET_TCP_SNAP.get() {
        Some(m) => r.read(m, |rd, slot| match slot.as_ref() {
            Some(s) => rd.entries(1).bytes((s.established.capacity() * 16 + 128) as u64).estimate(),
            None => rd.entries(0).bytes(0),
        }),
        None => r.entries(0).bytes(0),
    }]
}

fn parse_established_tcp(table: &str, out: &mut Vec<(u16, u64)>) {
    for row in table.lines().skip(1) {
        let mut fields = row.split_whitespace();
        let Some(rem_addr) = fields.nth(2) else { continue };
        let Some(st) = fields.next() else { continue };
        if st != "01" {
            continue;
        }
        let Some(inode_str) = fields.nth(5) else { continue };
        let Some(port_hex) = rem_addr.rsplit(':').next() else { continue };
        let (Ok(port), Ok(inode)) = (u16::from_str_radix(port_hex, 16), inode_str.parse::<u64>()) else {
            continue;
        };
        out.push((port, inode));
    }
}

fn read_established_tcp(dir: &Path) -> Vec<(u16, u64)> {
    let mut out = Vec::new();
    for t in ["tcp", "tcp6"] {
        // fail-open-allow: a TCP table that will not read (the process ended, or no tcp6) shows no open request; the hook record still decides
        if let Ok(table) = std::fs::read_to_string(dir.join("net").join(t)) {
            parse_established_tcp(&table, &mut out);
        }
    }
    out
}

/// How many of `pid`'s sockets are ESTABLISHED to `port` (its own view of the TCP tables).
pub fn open_requests(proc_root: &Path, pid: i64, port: u16) -> usize {
    let dir = proc_root.join(pid.to_string());
    let Ok(fds) = std::fs::read_dir(dir.join("fd")) else { return 0 };
    let mut inodes: Vec<u64> = fds
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|link| {
            link.to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|s| s.parse::<u64>().ok())
        })
        .collect();
    if inodes.is_empty() {
        return 0;
    }
    inodes.sort_unstable();
    inodes.dedup();
    let count_matching = |established: &[(u16, u64)]| -> usize {
        established
            .iter()
            .filter(|&&(p, ino)| p == port && inodes.binary_search(&ino).is_ok())
            .count()
    };
    if let Ok(net_ns) = std::fs::read_link(dir.join("ns").join("net")) {
        let net_ns = net_ns.into_os_string();
        let now = std::time::Instant::now();
        let lock = NET_TCP_SNAP.get_or_init(|| Mutex::new(None));
        if let Ok(slot) = lock.lock() {
            if let Some(s) = slot.as_ref() {
                if s.proc_root == proc_root && s.net_ns == net_ns && now.duration_since(s.at) < NET_TCP_SNAP_TTL {
                    return count_matching(&s.established);
                }
            }
        }
        let established = read_established_tcp(&dir);
        let ans = count_matching(&established);
        if let Ok(mut slot) = lock.lock() {
            *slot = Some(NetTcpSnap {
                proc_root: proc_root.to_path_buf(),
                net_ns,
                at: now,
                established,
            });
        }
        return ans;
    }
    count_matching(&read_established_tcp(&dir))
}

/// How deep and how wide a seat's process tree is read.
const TREE_HOPS: usize = 64;
const TREE_MAX: usize = 4096;

/// The kernel's own children of `pid` (every thread's `task/<tid>/children`).
fn children(proc_root: &Path, pid: i64) -> Vec<i64> {
    let Ok(tasks) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else { return Vec::new() };
    let mut found: Vec<i64> = tasks
        .flatten()
        // fail-open-allow: a thread that ended between the listing and the read has no children to show
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|text| text.split_whitespace().filter_map(|w| w.parse().ok()).collect::<Vec<i64>>())
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

fn argv(proc_root: &Path, pid: i64) -> Vec<String> {
    // fail-open-allow: gather::proc_cmdline's rule: an unread cmdline (a process gone mid-walk) is no tool shell
    std::fs::read(proc_root.join(pid.to_string()).join("cmdline"))
        .map(|raw| raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
        .unwrap_or_default()
}

/// A tool shell: Claude Code's Bash tool runs each command under its shell snapshot, and the hub-cost hook wraps it in
/// a `call_<hex>.sh` or `repl_<uuid>.sh` script.
fn tool_shell(command: &str) -> bool {
    command.contains("/shell-snapshots/snapshot-") || command.contains("/hub-cost/scripts/") || crate::wake::waiters::wrapper_end(command).is_some()
}

/// The first live tool process under any of `pids` (the seat's processes), or Err when one of them is not in the process
/// table, so no absence is proven. The relaunch guard asks it of a shell its transcript launched and never saw end.
pub fn tool_process_of(proc_root: &Path, pids: &[i64]) -> Result<Option<(i64, String)>, String> {
    if pids.is_empty() {
        return Err("no process of the seat is named".to_owned());
    }
    if let Some(gone) = pids.iter().find(|p| !proc_root.join(p.to_string()).join("task").is_dir()) {
        return Err(format!("process {gone} is not in the process table"));
    }
    Ok(pids.iter().find_map(|pid| tool_process(proc_root, *pid)))
}

/// The first live tool process tree under `pid` that is not a waiter's: (its pid, what it runs).
pub fn tool_process(proc_root: &Path, pid: i64) -> Option<(i64, String)> {
    let mut todo = vec![(pid, 0usize)];
    let mut seen = BTreeSet::from([pid]);
    while let Some((at, depth)) = todo.pop() {
        if depth >= TREE_HOPS || seen.len() > TREE_MAX {
            break;
        }
        for child in children(proc_root, at) {
            if !seen.insert(child) {
                continue;
            }
            let words = argv(proc_root, child);
            if tool_shell(&words.join(" ")) {
                if let Some(head) = working_tree(proc_root, child, words) {
                    return Some((child, head));
                }
                continue;
            }
            todo.push((child, depth + 1));
        }
    }
    None
}

/// The index just past a hook tool script in `command`: a hub-cost `call_`/`repl_` wrapper, else any
/// `hub-cost/scripts/<name>.sh` (pi's `chatcmpl-tool-<id>.sh`): the command it runs begins there.
fn script_end(command: &str) -> Option<usize> {
    crate::wake::waiters::wrapper_end(command).or_else(|| {
        let at = command.find("/hub-cost/scripts/")?;
        command[at..].find(".sh").map(|end| at + end + 3)
    })
}

/// The tool tree at `root`: None when any process of it is a `fleet chat wait` (the seat's waiter), else the command it runs.
fn working_tree(proc_root: &Path, root: i64, root_words: Vec<String>) -> Option<String> {
    let mut todo = vec![(root, root_words, 0usize)];
    let mut head: Option<String> = None;
    let mut count = 0usize;
    while let Some((at, words, depth)) = todo.pop() {
        count += 1;
        if crate::wake::waiters::words(&words).is_some() {
            return None;
        }
        let command = words.join(" ");
        if head.is_none() {
            if let Some(end) = script_end(&command) {
                head = Some(command[end..].trim().to_owned()).filter(|h| !h.is_empty());
            }
        }
        if depth < TREE_HOPS && count < TREE_MAX {
            for child in children(proc_root, at) {
                todo.push((child, argv(proc_root, child), depth + 1));
            }
        }
    }
    let head = head.unwrap_or_else(|| argv(proc_root, root).join(" "));
    Some(clip(&head, 160))
}
