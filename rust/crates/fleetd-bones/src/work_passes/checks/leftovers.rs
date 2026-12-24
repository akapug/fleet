//! THE CLASS. A leftover outlives the helper that made it: a seat's background task blocked in read(0) on the harness's
//! stdin socket (the harness never closes it, so it can never finish), an init- or systemd-parented script in a gone
//! session's scratchpad, an idle bare-shell pane no seat claims. Each tick lists every candidate with its owner and age
//! into `<fleet global>/.state/leftovers.json`; from `bones.leftovers.act_from` (shipped empty: a host sets its own, so
//! no composed resident or test run ever signals a real process) each item's owning seat is paged once and each act is
//! one intent-log line.
//!
//! WHAT IT NEVER TOUCHES: a seat's own agent process; a process with no seat name; another user's process; this
//! resident. Scratchpad files are the disk step's seat_scratch class, wallholds the census, CPU runaways the host's
//! reapers: this pass lists none of them.

use super::{find_leftover_candidates, LeftoverItem, LeftoversConfig, PaneEntry, ProcEntry};
use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::settings::file_values;
use crate::Bones;
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:leftovers";
pub const MEMO: &str = "leftovers.json";
const MAX_PROC_BYTES: u64 = 1 << 20;
const MAX_SYSCALL_BYTES: u64 = 4096;

/// One keyed DM to a seat: (seat, text, key) (fleetd_bones::bnw::Tell).
pub type Tell = crate::bnw::Tell;
pub type Kill = Arc<dyn Fn(u32) -> Result<(), String> + Send + Sync>;

pub trait Panes: Send + Sync {
    /// (rows, error): the host's held panes, or why the read failed.
    fn rows(&self) -> (Vec<PaneRow>, Option<String>);
    /// The handles some seat record claims.
    fn claimed(&self) -> Vec<String>;
    fn close(&self, _handle: &str) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct PaneRow {
    pub handle: String,
    pub title: String,
    pub leader: u32,
    pub shell: bool,
    pub alive: bool,
    pub orphaned: bool,
    pub last_output_s: f64,
}

pub const DEFAULT_SCRATCHPAD_RE: &str =
    r"/claude-\d+/[^/]+/(?P<session>[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:/|$)";
const DEFAULT_AGENT_NAMES: [&str; 10] = ["claude", "devin", "codex", "agy", "cursor-agent", "gemini", "opencode", "kimi", "grok", "goose"];
const DEFAULT_PROBE_ENV: [&str; 4] = ["HOME", "XDG_CONFIG_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];
const DEFAULT_SHELLS: [&str; 5] = ["bash", "sh", "zsh", "dash", "fish"];

#[derive(Clone, Debug)]
pub struct LeftoversSettings {
    pub enabled: bool,
    pub every_s: f64,
    pub act_from: String,
    pub hung_stdin_s: f64,
    pub orphan_s: f64,
    pub probe_s: f64,
    pub pane_idle_s: f64,
    pub scratchpad_re: String,
    pub agent_names: Vec<String>,
    pub probe_env: Vec<String>,
    pub shells: Vec<String>,
    pub intent_log_file: String,
}

impl LeftoversSettings {
    pub fn read(values: &Map<String, Value>) -> Result<LeftoversSettings, String> {
        let want = |key: &str, want: &str| -> Result<Option<&Value>, String> {
            match values.get(key) {
                None => Ok(None),
                Some(v) if match want {
                    "bool" => v.is_boolean(),
                    "text" => v.is_string(),
                    "number" => v.is_number(),
                    "words" => v.is_array(),
                    _ => false,
                } => Ok(Some(v)),
                Some(v) => Err(format!("setting {key}: expected {want} (got {v})")),
            }
        };
        let bool_at = |key: &str, default: bool| -> Result<bool, String> { Ok(want(key, "bool")?.and_then(Value::as_bool).unwrap_or(default)) };
        let num_at = |key: &str, default: f64, min: f64, max: f64| -> Result<f64, String> {
            let n = match values.get(key) {
                None => default,
                Some(v) => {
                    let n = v.as_f64().ok_or_else(|| format!("setting {key}: expected a number"))?;
                    n.clamp(min, max)
                }
            };
            Ok(n)
        };
        let text_at = |key: &str, default: &str| -> Result<String, String> { match values.get(key) {
            None => Ok(default.to_string()),
            Some(v) => Ok(v.as_str().ok_or_else(|| format!("setting {key}: expected text"))?.to_string()),
        } };
        let words_at = |key: &str, default: &[&'static str]| -> Result<Vec<String>, String> { match values.get(key) {
            None => Ok(default.iter().map(|s| (*s).to_string()).collect()),
            Some(v) => {
                let arr = v.as_array().ok_or_else(|| format!("setting {key}: expected words"))?;
                let mut out = Vec::new();
                for item in arr {
                    out.push(item.as_str().ok_or_else(|| format!("setting {key}: expected words"))?.to_string());
                }
                Ok(out)
            }
        } };
        Ok(LeftoversSettings {
            enabled: bool_at("bones.leftovers.enabled", true)?,
            every_s: num_at("bones.leftovers.every_s", 600.0, 60.0, 86400.0)?,
            act_from: text_at("bones.leftovers.act_from", "")?,
            hung_stdin_s: num_at("bones.leftovers.hung_stdin_s", 1800.0, 60.0, 604800.0)?,
            orphan_s: num_at("bones.leftovers.orphan_s", 3600.0, 60.0, 604800.0)?,
            probe_s: num_at("bones.leftovers.probe_s", 1800.0, 60.0, 604800.0)?,
            pane_idle_s: num_at("bones.leftovers.pane_idle_s", 86400.0, 600.0, 2592000.0)?,
            scratchpad_re: text_at("bones.leftovers.scratchpad_re", DEFAULT_SCRATCHPAD_RE)?,
            agent_names: words_at("bones.leftovers.agent_names", &DEFAULT_AGENT_NAMES)?,
            probe_env: words_at("bones.leftovers.probe_env", &DEFAULT_PROBE_ENV)?,
            shells: words_at("bones.leftovers.shells", &DEFAULT_SHELLS)?,
            intent_log_file: text_at("home.intent_log_file", "intent-log.txt")?,
        })
    }

    pub fn act_from_epoch(&self) -> Option<f64> {
        let raw = self.act_from.trim();
        if raw.is_empty() {
            return None;
        }
        fleetd_infra::time::UtcTimestamp::parse_iso_utc(raw).map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
    }

    pub fn config(&self) -> LeftoversConfig {
        LeftoversConfig {
            hung_stdin_s: self.hung_stdin_s,
            orphan_s: self.orphan_s,
            probe_s: self.probe_s,
            pane_idle_s: self.pane_idle_s,
            shells: self.shells.iter().cloned().collect(),
            agent_names: self.agent_names.iter().cloned().collect(),
        }
    }
}

// -- the process table ------------------------------------------------------------------------------------------------------

fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    fleetd_infra::fs::read_no_follow(path, max, false).ok().map(|(bytes, _)| bytes)
}

fn read_link(path: &Path) -> Option<String> {
    std::fs::read_link(path).ok().map(|p| p.to_string_lossy().into_owned())
}

fn parse_stat(raw: &[u8]) -> Option<(u32, u32, u64)> {
    let end = raw.iter().rposition(|b| *b == b')')?;
    let text = std::str::from_utf8(&raw[end + 2..]).ok()?;
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() < 20 || fields[0] == "Z" || fields[0] == "X" {
        return None;
    }
    let ppid = fields[1].parse().ok()?;
    let sid = fields[3].parse().ok()?;
    let start = fields[19].parse().ok()?;
    Some((ppid, sid, start))
}

fn is_agent_comm(comm: &str) -> bool {
    if comm == "claude" || comm == "claude.exe" {
        return true;
    }
    let mut parts = comm.split('.');
    let first = parts.next().unwrap_or("");
    !first.is_empty()
        && first.bytes().all(|c| c.is_ascii_digit())
        && comm.split('.').nth(1).is_some_and(|p| p.bytes().next().is_some_and(|c| c.is_ascii_digit()))
}

fn scratch_session_of(argv: &[String], cwd: Option<&str>, re: &fleetd_infra::regex::Regex) -> Option<String> {
    let texts = argv.iter().map(|a| a.as_str()).chain(cwd);
    for text in texts {
        if let Some(caps) = re.captures(text) {
            if let Some(m) = caps.name("session") {
                return Some(m.as_str().to_lowercase());
            }
        }
    }
    None
}

pub fn read_table(proc: &Path, hung_stdin_s: f64, scratchpad_re: &str) -> BTreeMap<u32, ProcEntry> {
    let Ok(entries) = std::fs::read_dir(proc) else { return BTreeMap::new() };
    let up = read_bounded(&proc.join("uptime"), 256)
        .and_then(|b| std::str::from_utf8(&b).ok()?.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    let hz = fleetd_infra::proc::clock_ticks().unwrap_or(100) as f64;
    let uid = fleetd_infra::fs::current_uid();
    let me = std::process::id();
    let re = fleetd_infra::regex::python(scratchpad_re).ok();
    let mut cheap: BTreeMap<u32, ProcEntry> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) || name.parse::<u32>() == Ok(me) {
            continue;
        }
        let base = proc.join(&name);
        if entry.metadata().map(|m| m.uid()).unwrap_or(u32::MAX) != uid {
            continue;
        }
        let Some(stat) = read_bounded(&base.join("stat"), MAX_PROC_BYTES) else { continue };
        let Some((ppid, sid, start)) = parse_stat(&stat) else { continue };
        let comm = read_bounded(&base.join("comm"), 256)
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();
        let argv: Vec<String> = read_bounded(&base.join("cmdline"), MAX_PROC_BYTES)
            .map(|b| {
                String::from_utf8_lossy(&b)
                    .split('\0')
                    .filter(|a| !a.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let seat = read_bounded(&base.join("environ"), MAX_PROC_BYTES)
            .and_then(|b| {
                String::from_utf8_lossy(&b)
                    .split('\0')
                    .find_map(|item| item.strip_prefix("FLEET_CHAT_NAME="))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        let cwd = read_link(&base.join("cwd"));
        let scratch_session = re.as_ref().and_then(|re| scratch_session_of(&argv, cwd.as_deref(), re));
        let pid: u32 = name.parse().unwrap_or_default();
        cheap.insert(
            pid,
            ProcEntry {
                pid,
                ppid,
                sid,
                start,
                comm,
                argv,
                age_s: (up - start as f64 / hz).max(0.0),
                seat,
                is_agent: false,
                syscall: Vec::new(),
                fd0: None,
                fd1: None,
                fd1_size: None,
                scratch_session,
            },
        );
    }
    for row in cheap.values_mut() {
        row.is_agent = is_agent_comm(&row.comm);
    }
    // The deep rows: a hung-stdin candidate could be (a seat's non-agent process past its bound) and the ancestors its
    // output walk climbs to the seat's agent process.
    let mut deep: BTreeSet<u32> = BTreeSet::new();
    for row in cheap.values().filter(|r| {
        r.seat.is_some() && !r.is_agent && r.age_s >= hung_stdin_s
    }) {
        let mut cur = Some(row.pid);
        let mut seen = HashSet::new();
        while let Some(pid) = cur {
            if !seen.insert(pid) {
                break;
            }
            deep.insert(pid);
            cur = cheap.get(&pid).map(|r| r.ppid);
        }
    }
    for pid in deep {
        let Some(row) = cheap.get_mut(&pid) else { continue };
        let base = proc.join(pid.to_string());
        row.syscall = read_bounded(&base.join("syscall"), MAX_SYSCALL_BYTES)
            .map(|b| String::from_utf8_lossy(&b).split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        row.fd0 = read_link(&base.join("fd").join("0"));
        row.fd1 = read_link(&base.join("fd").join("1"));
        row.fd1_size = std::fs::metadata(base.join("fd").join("1"))
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.len());
    }
    cheap
}

// -- one pass: candidates, act, page, state ----------------------------------------------------------------------------------

/// The panes as the detection reads them: each host row as a `PaneEntry`, its claim from the host's claimed handles.
fn pane_entries(panes: &dyn Panes) -> (Vec<PaneEntry>, Option<String>) {
    let (rows, error) = panes.rows();
    if let Some(why) = error {
        return (Vec::new(), Some(why));
    }
    let claimed: BTreeSet<String> = panes.claimed().into_iter().collect();
    let entries = rows
        .into_iter()
        .filter(|r| !r.handle.is_empty())
        .map(|r| PaneEntry {
            handle: r.handle.clone(),
            title: r.title,
            leader: r.leader,
            shell: r.shell,
            alive: r.alive,
            orphaned: r.orphaned,
            claimed: claimed.contains(&r.handle),
            last_output_s: r.last_output_s,
        })
        .collect();
    (entries, None)
}

pub fn page_text(item: &LeftoverItem, acted: bool) -> String {
    let head = format!(
        "[gc] a leftover under your name, {}: {}, age {}. {}.",
        item.pattern,
        item.what,
        crate::work_passes::format_span(item.age_s as f64),
        item.why
    );
    if acted && item.pattern == "hung-stdin" {
        return format!("{head} Stopped it (SIGTERM). If its work still matters, re-run it with </dev/null so it cannot wait on stdin.");
    }
    if acted {
        return format!("{head} Stopped it (SIGTERM).");
    }
    format!("{head} Not stopped: only you know whether it still has a purpose; stop it if it has none.")
}

// writes: fleet's own
fn do_act(
    item: &LeftoverItem,
    state_root: &Path,
    proc: &Path,
    panes: Option<&Arc<dyn Panes>>,
    kill: Option<&Kill>,
    s: &LeftoversSettings,
    now: f64,
) -> String {
    let fresh = read_table(proc, s.hung_stdin_s, &s.scratchpad_re);
    let (pane_entries, pane_error) = match panes {
        Some(host) => pane_entries(host.as_ref()),
        None => (Vec::new(), None),
    };
    if let Some(why) = pane_error {
        return format!("failed: pane host: {why}");
    }
    let again = find_leftover_candidates(&fresh, &s.config(), &pane_entries)
        .into_iter()
        .find(|c| c.key == item.key && c.act == item.act);
    if again.is_none() {
        return "skipped: the re-read no longer matches".into();
    }
    let result = if item.act == "close" {
        // The handle is the key's middle: `idle-shell-pane/<handle>@<leader>`.
        let handle = item.key.split_once('/').map_or("", |(_, rest)| rest).split('@').next().unwrap_or("");
        match panes {
            Some(host) => host.close(handle),
            None => Err("no pane host is bound here".into()),
        }
        .map(|()| "none needed (a bare shell; open a new pane)".to_string())
    } else {
        let ok = match kill {
            Some(kill) => kill(item.pid),
            None => {
                match i32::try_from(item.pid) {
                    Ok(pid) if fleetd_infra::proc::term_pid(pid) => Ok(()),
                    _ => Err("SIGTERM refused".to_string()),
                }
            }
        };
        ok.map(|_| {
            if item.pattern == "hung-stdin" {
                "re-run the task"
            } else {
                "start the probe again"
            }
            .to_string()
        })
    };
    let undo = match result {
        Ok(undo) => undo,
        Err(why) => return format!("failed: {why}"),
    };
    let line = format!(
        "{} {} ({}): {}; rollback: {}",
        if item.act == "close" { "closed" } else { "stopped (SIGTERM)" },
        item.what,
        item.pattern,
        item.why,
        undo
    );
    let name = s.intent_log_file.trim();
    let path = if name.is_empty() { state_root.join("intent-log.txt") } else { state_root.join(name) };
    let entry = format!("{} leftovers-gc: {}\n", fleetd_infra::time::epoch_ts(now as i64), line.replace('\n', " "));
    use std::io::Write;
    // The intent log is this resident's own state file: opened through the no-follow door (the house pattern in
    // checks.rs), so a symlinked path is refused rather than followed; the error is carried below, never collapsed.
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true);
    opts.create(true);
    let wrote = fleetd_infra::fs::open_no_follow(&path, &mut opts, false)
        .and_then(|mut fh| fh.write_all(entry.as_bytes()));
    match wrote {
        Ok(()) => "done".to_string(),
        Err(e) => format!("done; intent log write failed: {e}"),
    }
}

// writes: fleet's own
fn fire(
    state_root: &Path,
    proc: &Path,
    panes: Option<&Arc<dyn Panes>>,
    kill: Option<&Kill>,
    tell: &Tell,
    s: &LeftoversSettings,
    now: f64,
) -> Outcome {
    let state_dir = state_root.join(".state");
    let _ = std::fs::create_dir_all(&state_dir);
    let prior: Value = fleetd_infra::fs::read_no_follow(&state_dir.join(MEMO), 4 << 20, false)
        .ok()
        .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
        .filter(|v: &Value| v.is_object())
        .unwrap_or(Value::Null);
    let mut paged: Map<String, Value> = prior.get("paged").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut acted: Map<String, Value> = prior.get("acted").and_then(Value::as_object).cloned().unwrap_or_default();
    let table = read_table(proc, s.hung_stdin_s, &s.scratchpad_re);
    let mut notes = Vec::new();
    let pane_entries: Vec<PaneEntry> = match panes {
        Some(host) => {
            let (entries, error) = pane_entries(host.as_ref());
            if let Some(why) = error {
                notes.push(format!("pane host: {why}"));
            }
            entries
        }
        None => {
            notes.push("no pane host is bound here".into());
            Vec::new()
        }
    };
    let items = find_leftover_candidates(&table, &s.config(), &pane_entries);
    let acting = s.act_from_epoch().is_some_and(|start| now >= start);
    for item in &items {
        let key = &item.key;
        if acting && item.act != "report" && !acted.contains_key(key) {
            acted.insert(key.clone(), json!({"at": now, "outcome": do_act(item, state_root, proc, panes, kill, s, now)}));
        }
    }
    // Each act's outcome, read once so the maps below borrow nothing.
    let outcomes: BTreeMap<String, String> = acted
        .iter()
        .map(|(k, v)| (k.clone(), v.get("outcome").and_then(Value::as_str).unwrap_or_default().to_string()))
        .collect();
    if acting {
        for item in &items {
            let key = &item.key;
            let Some(owner) = item.owner.clone() else { continue };
            if paged.contains_key(key) {
                continue;
            }
            let done = outcomes.get(key).is_some_and(|o| o.starts_with("done"));
            let text = page_text(item, done);
            let why = tell(&owner, &text, &format!("leftovers/{key}")).err();
            paged.insert(
                key.clone(),
                match why {
                    None => json!({"at": now}),
                    Some(e) => json!({"at": now, "undelivered": e}),
                },
            );
        }
    }
    // Keys are kept only while their item is still listed: a pid+start never recurs.
    let live: BTreeSet<String> = items.iter().map(|i| i.key.clone()).collect();
    paged.retain(|k, _| live.contains(k));
    acted.retain(|k, _| live.contains(k));
    let mut candidates: Vec<Value> = Vec::new();
    for item in &items {
        let mut row = serde_json::to_value(item).unwrap_or_else(|_| json!({"key": item.key}));
        if let Some(map) = row.as_object_mut() {
            map.insert("outcome".into(), json!(outcomes.get(&item.key).cloned().unwrap_or_default()));
        }
        candidates.push(row);
    }
    let doc = json!({
        "v": 1,
        "at": now,
        "mode": if acting { "act" } else { "report-only" },
        "act_from": s.act_from,
        "notes": notes,
        "candidates": candidates,
        "paged": paged,
        "acted": acted,
    });
    let bytes = dumps_value(&doc, Some(1), true).into_bytes();
    let _ = replace_atomic(&state_dir.join(MEMO), &bytes, ReplaceOptions { mode: 0o644 });
    Outcome::Changed
}

struct Tick {
    state_root: PathBuf,
    proc: PathBuf,
    panes: Option<Arc<dyn Panes>>,
    kill: Option<Kill>,
    tell: Tell,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match LeftoversSettings::read(&file_values(&self.state_root)) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(s.every_s));
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if !s.enabled {
            return Outcome::Unchanged;
        }
        fire(&self.state_root, &self.proc, self.panes.as_ref(), self.kill.as_ref(), &self.tell, &s, now)
    }
}

pub fn mount_with(
    bones: &Bones,
    proc: Option<&Path>,
    panes: Option<Arc<dyn Panes>>,
    kill: Option<Kill>,
    tell: Tell,
) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let s = LeftoversSettings::read(&file_values(&root))?;
    let proc = proc.map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("/proc"));
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: Some(fleetd_infra::time::safe_duration_secs(s.every_s)),
        at_start: true,
        doc: "each bones.leftovers.every_s: what a helper left running (hung-stdin, orphan-script, idle-shell-pane) with owner and age into <global>/.state/leftovers.json; from bones.leftovers.act_from acts on the provable ones".into(),
        body: Box::new(Tick {
            state_root: root,
            proc,
            panes,
            kill,
            tell,
        }),
    })
}

/// The live mount (the resident composes it): the live `/proc`, no pane host bound, the resident's own SIGTERM.
pub fn mount(bones: &Bones, tell: Tell) -> Result<(), String> {
    mount_with(bones, None, None, None, tell)
}
