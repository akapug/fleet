//! Owns: one census over base `procfs`, a harness classifier that sees *seatless* harnesses, session
//! binding by the process's own word, and waiter identification.
//!
//! ## What this module does NOT cover (named, so a caller is not lied to)
//!
//! ## The rule of the whole night: UNREADABLE is not EMPTY
//!
//! Every source is a [`Source`] with a [`SourceState`]. A source that was read and held nothing is
//! [`SourceState::Read`] with no rows; a source that would not read is [`SourceState::Unreadable`] with
//! its reason. [`Census::seats`] answers a [`Seats`] so a caller holding no seats from a clean read can
//! never confuse that with no seats from a read that dropped a source. [`crate::identity::Grant`] models
//! the same three-way distinction one level down; this is that shape, for a census.

use crate::duty::start_env::HELPER_AGENT_ENV;
use fleetd_infra::proc::strip_deleted;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// `Other` is a decided "not a harness"; `Unread` is a decision that could not be made because an exe
/// that decides it would not read. `Unread` is never `Other` — an unreadable exe proves nothing about
/// the process, and a census that folded it into `Other` would report a live harness as absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Anthropic,
    Codex,
    Vendor,
    Other,
    Unread,
}

impl Kind {
    pub fn as_word(&self) -> Option<&'static str> {
        match self {
            Kind::Anthropic => Some("anthropic"),
            Kind::Codex => Some("codex"),
            Kind::Vendor => Some("vendor"),
            Kind::Other => None,
            Kind::Unread => Some(UNREAD),
        }
    }
}

pub const UNREAD: &str = "unread";

pub const SHELL_COMMS: [&str; 12] = [
    "sh", "bash", "dash", "zsh", "fish", "ksh", "env", "exec", "timeout", "nohup", "nice", "cd",
];

const OPAQUE_COMMS: [&str; 6] = ["MainThread", "node", "nodejs", "bun", "deno", "electron"];

/// The fleet's own vendor install as a path segment ([`crate::harnessver::VENDOR_DIR`]): a vendor CLI fleet launched runs
/// from `<home>/.local/libexec/fleet-vendor/<name>`, so its executable path names it a harness with no register binding.
const VENDOR_INSTALL_SEGMENT: &str = "/.local/libexec/fleet-vendor/";

const WAITER_COMMS: [&str; 5] = ["fleet", "fleetc", "python3", "python3.14", "python"];

const WAITER_WRAPPERS: &[&str] = &["timeout", "gnutimeout", "nice", "env", "stdbuf", "ionice", "nohup", "setsid"];

const PANE_ENV: &str = "ORCA_TERMINAL_HANDLE";

/// The environ name [`crate::host::headless::Headless::start`] gives every process it starts in a headless pane:
/// carries the pane handle into the census and distinguishes a headless-host main seat (whose stdin is `/dev/null`
/// by design) from an accidental stdin-redirected one-shot process. Helpers carry [`HELPER_AGENT_ENV`] (and `-p`)
/// and stay `child: true, headless: true`.
pub const HEADLESS_HANDLE_ENV: &str = "FLEET_HEADLESS_HANDLE";

const FAMILY_ENV: &str = "FLEET_MODEL_FAMILY";

const ANCESTOR_HOPS: usize = 25;

const CLAUDE_NAMES: [&str; 2] = ["claude", "claude.exe"];

const HOME_KEYS: [(&str, &str, &str); 2] = [
    ("anthropic", "CLAUDE_CONFIG_DIR", ".claude"),
    ("codex", "CODEX_HOME", ".codex"),
];

/// A reader that answered, or could not.
///
/// The whole point: `Read` with nothing is an answer; `Unreadable` is not. A caller may treat an absent
/// fact as absent only when its source says `Read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceState {
    /// The source was read. It may have held nothing; that is a measured zero.
    Read,
    /// The source would not read. The reason is carried; the answer is UNKNOWN.
    Unreadable(String),
    /// The source was never asked, for a named reason (no remote seat, no node bound).
    NotApplicable(String),
}

impl SourceState {
    /// Did this source answer? Only then may its emptiness be believed.
    pub fn answered(&self) -> bool {
        matches!(self, SourceState::Read)
    }
}

/// One source the census reads, so a caller names *which* read failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    ProcListing,
    Stat,
    Exe,
    Cmdline,
    Environ,
    Cwd,
    Status,
    HookSession,
    HarnessSession,
}

/// A read the census refused to complete, named with how much it left out (a census that bounds its
/// walk says what it skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    /// What was left out.
    pub what: String,
    /// How many entries were not read.
    pub count: usize,
    /// Why the bound stopped the read.
    pub why: String,
}

/// The seats a census knows, or the reason it cannot say.
///
/// `Known` may be empty: a clean read of a host with no seats. `Unknown` never equals `Known(vec![])`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seats<'a> {
    /// The listing was read; these are the seats it held (possibly none).
    Known(Vec<&'a str>),
    /// The listing would not read; the seat set is UNKNOWN, carrying the reason.
    Unknown(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub pid: i32,
    pub ppid: i32,
    pub starttime: u64,
    pub comm: String,
    pub kind: Kind,
    pub cli: &'static str,
    pub seat: Option<String>,
    pub home: Option<String>,
    pub attribution: &'static str,
    pub session: Option<String>,
    pub session_via: Option<&'static str>,
    pub family_env: Option<String>,
    pub session_shared: bool,
    pub harness_pid: Option<i32>,
    pub cwd: Option<String>,
    pub pane: Option<String>,
    pub leader: Option<i32>,
    pub parent_pid: Option<i32>,
    pub headless: bool,
    pub child: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaiterLineage {
    pub starttime: u64,
    pub main: Option<(i32, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Census {
    pub rows: Vec<Row>,
    pub by_seat: BTreeMap<String, Vec<i32>>,
    pub waiters: BTreeMap<String, Vec<i32>>,
    /// Each seat's waiters whose wake sink or fleet home would not read, with the reason: UNKNOWN, neither covered (`waiters`) nor
    /// DEAF (absent). A pty waiter whose seat's `/dev/ptmx` masters could not be listed lands here.
    pub waiters_unproven: BTreeMap<String, Vec<(i32, String)>>,
    pub waiter_lineage: BTreeMap<i32, WaiterLineage>,
    /// Per-source readability: how many sources read is answered here, not by a count of rows.
    pub sources: BTreeMap<Source, SourceState>,
    /// Reads this pass bounded or refused, named (never silently dropped).
    pub skipped: Vec<Skip>,
    pub unclassified: Vec<i32>,
    /// Seats, by current name, whose process set this pass could not prove: a process runs under a former name of the
    /// seat, and whether that name is still another seat's own did not read. Such a seat is never read gone.
    pub names_unproven: BTreeMap<String, String>,
    /// Harness mains that serve another fleet home of this box, by the seat name they carry: that home's seat, never this
    /// one's. Their rows stay (an account and a pane they use are in use), and `rows[].seat` says whose they are in words
    /// that are no seat's name.
    pub other_homes: BTreeMap<String, Vec<i32>>,
    /// Harness mains whose fleet home would not read, by the seat name they carry, with the reason. Their rows name no seat
    /// of this home either, so no verb freezes, stops or binds to one; the seat is never read gone beside one ([`Census::unproven`]).
    pub homes_unproven: BTreeMap<String, Vec<(i32, String)>>,
    /// Harness processes whose own environ would not read this pass (the exec window of a program just starting, or a
    /// read that failed), with the reason and the harness kind the classifier gave them. One such process makes the walk
    /// incomplete, but it is no seat's absence and no seat's blindness on its own: a reader that must not read a seat gone
    /// or blind beside one asks [`Census::env_unreadable`] for the process and names it, rather than blanking every seat.
    pub env_unreadable: Vec<(i32, String, Kind)>,
}

impl Default for Census {
    fn default() -> Self {
        let sources = [
            Source::ProcListing,
            Source::Stat,
            Source::Exe,
            Source::Cmdline,
            Source::Environ,
            Source::Cwd,
            Source::Status,
            Source::HookSession,
            Source::HarnessSession,
        ]
            .into_iter().map(|s| (s, SourceState::Read)).collect();
        Self { rows: Vec::new(), by_seat: BTreeMap::new(), waiters: BTreeMap::new(), waiters_unproven: BTreeMap::new(), waiter_lineage: BTreeMap::new(), sources, skipped: Vec::new(), unclassified: Vec::new(), names_unproven: BTreeMap::new(), other_homes: BTreeMap::new(), homes_unproven: BTreeMap::new(), env_unreadable: Vec::new() }
    }
}

impl Census {
    /// The seats this pass knows, or the reason it cannot say.
    ///
    /// An unreadable or unasked `ProcListing` is [`Seats::Unknown`]; a clean listing is [`Seats::Known`]
    /// even when empty. A per-pid source that dropped shows in [`Census::complete`], not here.
    pub fn seats(&self) -> Seats<'_> {
        match self.sources.get(&Source::ProcListing) {
            Some(SourceState::Read) => {
                Seats::Known(self.by_seat.keys().map(String::as_str).collect())
            }
            Some(SourceState::Unreadable(why)) | Some(SourceState::NotApplicable(why)) => {
                Seats::Unknown(why)
            }
            None => Seats::Unknown("the proc listing was never read"),
        }
    }

    /// Whether `pid` carries a seat's name and is not proven to serve this walk's fleet home: no process of a seat here.
    pub(crate) fn stranger(&self, pid: i32) -> bool {
        self.other_homes.values().any(|pids| pids.contains(&pid)) || self.homes_unproven.values().flatten().any(|(p, _)| *p == pid)
    }

    /// Every process no verb of this home may freeze: the strangers, and those whose identity did not read.
    pub(crate) fn untouchable(&self) -> Vec<i32> {
        self.rows.iter().map(|r| r.pid).filter(|pid| self.stranger(*pid)).chain(self.unclassified.iter().copied()).collect()
    }

    /// Why `seat`'s recorded pane is not its to close: a stranger runs in the pane `handle` names or `leader` leads (a
    /// handle outlives what ran under it), and no process of the seat does.
    pub(crate) fn held_by_stranger(&self, seat: &str, handle: &str, leader: Option<i64>) -> Option<String> {
        let here: Vec<&Row> = self.rows.iter().filter(|r| !r.child && (r.pane.as_deref() == Some(handle) || (leader.is_some() && r.leader.map(i64::from) == leader))).collect();
        if here.iter().any(|r| r.seat.as_deref() == Some(seat)) { return None; }
        here.iter().find(|r| self.stranger(r.pid)).map(|r| format!("its pane {handle} now runs process {}, which is not proven this fleet home's", r.pid))
    }

    /// Why this walk cannot say which processes are `seat`'s, naming them: a process under its name whose fleet home did
    /// not read, or one filed under a name that may be another seat's.
    pub(crate) fn unproven(&self, seat: &str) -> Option<String> {
        // A headless run is no window of a seat, so one leaves nothing to prove.
        let window = |pid: i32| !self.rows.iter().any(|r| r.pid == pid && r.headless);
        let homes = self.homes_unproven.get(seat).into_iter().flatten().filter(|(pid, _)| window(*pid)).map(|(pid, why)| format!("process {pid} carries its name and may be another fleet home's: {why}"));
        let said: Vec<String> = homes.chain(self.names_unproven.get(seat).cloned()).collect();
        (!said.is_empty()).then(|| said.join("; "))
    }

    /// Whether a seat this walk files no process under has none: Err with why it cannot say. Only a whole census proves an absence.
    pub(crate) fn absence(&self, seat: &str) -> Result<(), String> {
        if !self.complete() { return Err("the process census did not read complete".to_owned()); }
        self.unproven(seat).map_or(Ok(()), Err)
    }

    /// Files every process and every waiter under its seat's current name. A seat renamed while it runs keeps the name its
    /// start froze in its environ (crate::rename), and a waiter armed before the rename keeps it too, so the walk files both
    /// under the name it had; a reader asking by the new name alone would read the seat gone or deaf, and the former name a
    /// seat of its own. `current` answers a filed name's current name, or None to keep it (the name is current, or a seat
    /// record of its own still holds it), or the current name with why it could not be proven either way: everything filed
    /// under that name stays where it is and that seat is marked in [`Census::names_unproven`]. Each per-seat map
    /// (`rows[].seat`, `by_seat`, `waiters`, `waiters_unproven`, `homes_unproven`) moves, merged into what the current name already holds.
    pub fn file_under_current_names(&mut self, current: impl Fn(&str) -> Option<Result<String, (String, String)>>) {
        let filed: BTreeSet<&str> = self.by_seat.keys().chain(self.waiters.keys()).chain(self.waiters_unproven.keys()).chain(self.homes_unproven.keys()).map(String::as_str)
            .chain(self.rows.iter().filter_map(|r| r.seat.as_deref())).collect();
        let mut moves: Vec<(String, String)> = Vec::new();
        let mut unproven: Vec<(String, String)> = Vec::new();
        for old in filed {
            match current(old) {
                Some(Ok(new)) if !new.eq_ignore_ascii_case(old) => moves.push((old.to_owned(), new)),
                Some(Err((new, why))) if !new.eq_ignore_ascii_case(old) => unproven.push((new, format!("a process runs under {old}, a former name of it, and {why}"))),
                _ => {}
            }
        }
        self.names_unproven.extend(unproven);
        for (old, new) in moves {
            for row in self.rows.iter_mut().filter(|r| r.seat.as_deref() == Some(old.as_str())) {
                row.seat = Some(new.clone());
            }
            for pids in [&mut self.by_seat, &mut self.waiters] {
                if let Some(moved) = pids.remove(&old) {
                    let mine = pids.entry(new.clone()).or_default();
                    mine.extend(moved);
                    mine.sort_unstable();
                    mine.dedup();
                }
            }
            for unread in [&mut self.waiters_unproven, &mut self.homes_unproven] {
                if let Some(moved) = unread.remove(&old) {
                    let mine = unread.entry(new.clone()).or_default();
                    mine.extend(moved);
                    mine.sort_by_key(|&(pid, _)| pid);
                    mine.dedup_by_key(|&mut (pid, _)| pid);
                }
            }
        }
    }

    /// Every source read and nothing skipped. The one predicate a capacity decision may trust to mean
    /// "this seat set is whole".
    pub fn complete(&self) -> bool {
        self.skipped.is_empty()
            && self.unclassified.is_empty()
            && self.sources.values().all(SourceState::answered)
    }

    /// Every source that did not answer, with its reason. Empty means a clean pass.
    pub fn unreadable(&self) -> Vec<(Source, &str)> {
        self.sources
            .iter()
            .filter_map(|(source, state)| match state {
                SourceState::Unreadable(why) | SourceState::NotApplicable(why) => {
                    Some((*source, why.as_str()))
                }
                SourceState::Read => None,
            })
            .collect()
    }

    /// Mark a source unreadable, keeping the first reason a pass gives it.
    fn fail(&mut self, source: Source, why: impl Into<String>) {
        if matches!(self.sources.get(&source), Some(SourceState::Read) | None) {
            self.sources
                .insert(source, SourceState::Unreadable(why.into()));
        }
    }
}


fn opaque_comm(comm: &str) -> bool {
    OPAQUE_COMMS.contains(&comm) || comm.starts_with("python") || comm.starts_with("node-")
}

/// How many bytes of `\d+(\.\d+)+` lead `text`, or 0 when none do: the regex's longest match at the start.
fn version_prefix(text: &str) -> usize {
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut end = digits(0);
    if end == 0 {
        return 0;
    }
    let mut groups = 0;
    while bytes.get(end) == Some(&b'.') && digits(end + 1) > 0 {
        end += 1 + digits(end + 1);
        groups += 1;
    }
    if groups == 0 {
        0
    } else {
        end
    }
}

fn version_comm(comm: &str) -> bool {
    version_prefix(comm) > 0
}

fn versioned_exe(path: &str) -> bool {
    let needle = "/claude/versions/";
    let Some(at) = path.rfind(needle) else {
        return false;
    };
    let tail = &path[at + needle.len()..];
    let tail = tail.strip_suffix('/').unwrap_or(tail);
    !tail.is_empty() && version_prefix(tail) == tail.len()
}

/// `os.path.basename`.
fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, tail)| tail)
}

fn is_claude(comm: &str, exe: Option<&str>) -> Option<bool> {
    if CLAUDE_NAMES.contains(&comm.trim()) {
        return Some(true);
    }
    match exe {
        Some(path) => {
            let path = strip_deleted(path);
            Some(CLAUDE_NAMES.contains(&basename(path)) || versioned_exe(path))
        }
        // An exe that would not read: a versioned comm cannot be told, and that makes the walk incomplete.
        None if version_comm(comm.trim()) => None,
        None => Some(false),
    }
}

fn vendor_opaque(exe: Option<&str>, argv0: Option<&str>, vendored: &BTreeSet<String>) -> bool {
    let mut words: BTreeSet<&str> = BTreeSet::new();
    if let Some(first) = argv0 {
        if !first.is_empty() {
            words.insert(basename(first));
        }
    }
    if let Some(path) = exe.map(strip_deleted) {
        words.insert(basename(path));
        words.extend(path.split('/').filter(|part| !part.is_empty()));
    }
    vendored.iter().any(|word| words.contains(word.as_str()))
}

/// `exe` is the readlink of `/proc/<pid>/exe` when it read, `None` when it did not; `argv0` the first
/// cmdline word. It answers [`Kind::Unread`] exactly where an exe that decides the kind would not read,
/// never [`Kind::Other`].
pub fn classify(
    comm: &str,
    exe: Option<&str>,
    argv0: Option<&str>,
    vendored: &BTreeSet<String>,
) -> Kind {
    if vendored.contains(comm) {
        return Kind::Vendor;
    }
    if exe.map(strip_deleted).is_some_and(|path| path.contains(VENDOR_INSTALL_SEGMENT)) {
        return Kind::Vendor;
    }
    // Native Devin is not Claude Code; its own binary decides, and an unread exe is UNREAD.
    if comm == "devin" {
        return match exe {
            Some(path) if basename(strip_deleted(path)) == "devin" => Kind::Vendor,
            Some(_) => Kind::Other,
            None => Kind::Unread,
        };
    }
    if comm == "codex" {
        return Kind::Codex;
    }
    if opaque_comm(comm) && vendor_opaque(exe, argv0, vendored) {
        return Kind::Vendor;
    }
    match is_claude(comm, exe) {
        Some(true) => Kind::Anthropic,
        Some(false) => Kind::Other,
        None => Kind::Unread,
    }
}

/// Every process name `record`'s vendor CLI may run under: [`crate::recipe::vendor_comm`] and the other names its family's CLI goes by.
/// Whoever looks for the seat's process asks this; none when the record names no program.
pub fn vendor_names(record: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    crate::recipe::vendor_comm(record).map(|comm| names_of(&comm)).unwrap_or_default()
}

/// `comm`, then the other names the CLI it names runs under.
pub fn names_of(comm: &str) -> Vec<String> {
    let mut names = vec![comm.to_owned()];
    if let Some(row) = crate::recipe::FAMILIES.iter().find(|row| row.comms.contains(&basename(comm))) {
        names.extend(row.comms.iter().filter(|name| **name != comm).map(|name| (*name).to_owned()));
    }
    names
}

/// Whether a harness process of the given kind (`Kind::as_word`: "anthropic" / "codex" / "vendor" / "unread") could be a
/// process of the seat `record` names. A seat whose record's harness is the kind the process wears could be running it.
/// This is the one question a per-seat blind asks: not "is some process unreadable" (that leaves the walk incomplete, and
/// that is [`Census::complete`]'s answer), but "could this unreadable process be this seat's own". An "unread" process —
/// its exe would not read, so its kind is unknown — could be any seat's, and so could be this seat's own.
pub fn harness_matches_seat(word: &str, record: &serde_json::Map<String, serde_json::Value>) -> bool {
    let harness = record.get("harness").and_then(serde_json::Value::as_str).unwrap_or("");
    let cli = record.get("cli").and_then(serde_json::Value::as_str).unwrap_or("");
    let family = record.get("family").and_then(serde_json::Value::as_str).unwrap_or("");
    match word {
        "anthropic" => crate::recipe::turn_source(harness) == crate::recipe::TURN_HOOKS && !harness.is_empty(),
        // A codex seat is harness "vendor-cli" with cli "codex" (record.rs reads `cli`, not `harness`, for its family),
        // so the codex kind is read from the harness or the cli. A claude-proxy seat of family codex runs Claude, not
        // codex, so `family` alone does not make it a codex seat: its unread process is anthropic, not codex.
        "codex" => harness.eq_ignore_ascii_case("codex") || cli.eq_ignore_ascii_case("codex") || (family.eq_ignore_ascii_case("codex") && harness == crate::recipe::VENDOR_CLI),
        "vendor" => crate::recipe::turn_source(harness) == crate::recipe::TURN_DRIVER,
        "unread" => true,
        _ => false,
    }
}

pub fn resolve_home(
    provider: &str,
    env: &BTreeMap<String, String>,
) -> (Option<String>, Option<String>) {
    let Some(&(_, key, suffix)) = HOME_KEYS.iter().find(|(name, _, _)| *name == provider) else {
        return (None, None);
    };
    let (raw, source): (Option<String>, Option<&str>) = match env.get(key) {
        Some(value) => (Some(value.clone()), Some(key)),
        None => match env.get("HOME") {
            Some(home) if !home.is_empty() => (Some(format!("{home}/{suffix}")), Some("HOME")),
            _ => (None, None),
        },
    };
    match raw {
        Some(value) if !value.is_empty() && !value.contains('\0') && value.starts_with('/') => {
            (Some(value), source.map(str::to_owned))
        }
        _ => (None, None),
    }
}

pub(crate) fn claude_sessions(home: &str, cwd: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(claude_project(home, cwd)) else {
        return Vec::new();
    };
    let mut by_id: std::collections::BTreeMap<String, std::time::SystemTime> = std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some(stem) = fleetd_infra::transcript::stem(&name) else { continue };
        if stem.len() == 36 && !stem.starts_with("agent-") {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    by_id
                        .entry(stem.to_owned())
                        .and_modify(|best| {
                            if mtime > *best {
                                *best = mtime;
                            }
                        })
                        .or_insert(mtime);
                }
            }
        }
    }
    let mut found: Vec<(std::time::SystemTime, String)> =
        by_id.into_iter().map(|(session, mtime)| (mtime, session)).collect();
    found.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    found.into_iter().take(3).map(|(_, session)| session).collect()
}

pub use crate::sessions::is_valid_session_id as valid_session_id;

pub fn claude_project(home: &str, cwd: &str) -> String {
    const HARNESS_SLUG_UNITS: usize = 200;
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let units: Vec<u16> = cwd.encode_utf16().collect();
    let mut slug: String = units
        .iter()
        .map(|unit| match u8::try_from(*unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if units.len() > HARNESS_SLUG_UNITS {
        let mut value: u32 = 0;
        for unit in &units {
            value = value.wrapping_mul(31).wrapping_add(u32::from(*unit));
        }
        // The harness reads the 32-bit value as signed and takes its magnitude.
        let mut magnitude = i64::from(value as i32).unsigned_abs();
        let mut suffix = Vec::new();
        while magnitude > 0 {
            suffix.push(DIGITS[(magnitude % 36) as usize]);
            magnitude /= 36;
        }
        if suffix.is_empty() {
            suffix.push(b'0');
        }
        suffix.reverse();
        slug.truncate(HARNESS_SLUG_UNITS);
        slug.push('-');
        slug.push_str(&String::from_utf8_lossy(&suffix));
    }
    std::path::Path::new(home).join("projects").join(slug).to_string_lossy().into_owned()
}

/// Who works on the project `name` at `at` by the fleet's own books: a seat's record, or a session started in the folder under
/// one of the harness `homes` (patterns). None: nobody; what does not read is an Err. A harness names a session's folder by
/// the path it started in, so the folder's last two words find it by any of its names.
pub fn who_works_on(name: &str, at: &std::path::Path, global: &std::path::Path, homes: &[String]) -> Result<Option<String>, String> {
    let seats = crate::record::seat_projects_of(global).ok_or("the list of seats does not read")?;
    if seats.contains(name) {
        return Ok(Some("a seat's record names it".to_owned()));
    }
    let homes = crate::home::config_homes(homes, global.parent().unwrap_or(global));
    if homes.is_empty() {
        return Err("door.hook_homes finds no home, so whether a session worked there is not known".to_owned());
    }
    let folder = claude_project("", &at.to_string_lossy());
    let tail: Vec<String> = at.iter().rev().take(2).map(|w| w.to_string_lossy().into_owned()).collect();
    let tail = claude_project("", &format!("/{}", tail.into_iter().rev().collect::<Vec<_>>().join("/")));
    let (folder, tail) = (folder.trim_start_matches("projects/"), tail.trim_start_matches("projects/"));
    for store in homes.iter().map(|home| home.join("projects")) {
        let unread = |e: io::Error| format!("cannot read {}: {e}", store.display());
        // A link that leads nowhere is a store that does not read, not one with no session in it.
        if std::fs::symlink_metadata(&store).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        for row in std::fs::read_dir(&store).map_err(unread)? {
            let row = row.map_err(unread)?.file_name().to_string_lossy().into_owned();
            if row == folder || row.ends_with(tail) || row.contains(&format!("{tail}-")) {
                return Ok(Some(format!("sessions stand in {}", store.join(row).display())));
            }
        }
    }
    Ok(None)
}

/// The conversation of the agy `transcript` (`<root>/brain/<id>/.system_generated/logs/transcript.jsonl`) when another
/// conversation of the same root lists it as its subagent, the record [`agy_presence`] reads; None for a top-level one, and
/// when the root does not read.
pub fn agy_child(transcript: &std::path::Path) -> Option<String> {
    agy_parent(transcript).map(|(own, _)| own)
}

/// [`agy_child`]'s conversation and the one that lists it: (its own id, its parent's).
pub fn agy_parent(transcript: &std::path::Path) -> Option<(String, String)> {
    let own = transcript.ancestors().nth(3)?;
    let id = own.file_name()?.to_str()?;
    let record = format!(".system_generated/subagents/{id}.json");
    std::fs::read_dir(own.parent()?).ok()?.flatten().find(|e| e.file_name() != own.file_name().unwrap_or_default() && e.path().join(&record).is_file())
        .and_then(|e| Some((id.to_owned(), e.file_name().to_str()?.to_owned())))
}

pub fn agy_presence(proc_root: &std::path::Path, pid: i32) -> Result<(String, String), String> {
    let fds = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).map_err(|e| format!("pid {pid}'s fds did not read ({e})"))?;
    let lock_id = |name: &str| name.strip_suffix(".lock").filter(|id| (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).map(str::to_owned);
    let mut held: BTreeSet<(std::path::PathBuf, String)> = BTreeSet::new();
    for target in fds.flatten().filter_map(|e| std::fs::read_link(e.path()).ok()) {
        let (Some(id), Some(dir)) = (target.file_name().and_then(|n| n.to_str()).and_then(lock_id), target.parent()) else { continue };
        let Some(root) = dir.parent().filter(|_| dir.file_name().is_some_and(|n| n == "presence")) else { continue };
        if root.join("brain").join(&id).join(".system_generated/logs/transcript.jsonl").is_file() {
            held.insert((root.to_path_buf(), id));
        }
    }
    let child = |root: &std::path::Path, id: &str| held.iter().any(|(r, parent)| r == root && parent != id
        && root.join("brain").join(parent).join(".system_generated/subagents").join(format!("{id}.json")).is_file());
    let top: Vec<&(std::path::PathBuf, String)> = held.iter().filter(|(r, id)| !child(r, id)).collect();
    match top.as_slice() {
        [(root, id)] => Ok((root.display().to_string(), id.clone())),
        [] => Err(format!("pid {pid} holds no agy presence lock")),
        many => Err(format!("pid {pid} holds {} top-level agy conversations", many.len())),
    }
}

pub fn remote_node(record: &serde_json::Value) -> Option<String> {
    let node = record.as_object()?.get("node")?.as_str()?;
    if node.is_empty() || node == "hub" || node == "local" {
        None
    } else {
        Some(node.to_owned())
    }
}


/// `Census._headless` over already-read bytes: the cmdline words and the `fd/0` target when it read.
pub fn headless(cmdline: &[String], stdin: Option<&str>) -> bool {
    for word in cmdline {
        if word == "--" {
            break;
        }
        let bytes = word.as_bytes();
        if word == "-p"
            || word == "--print"
            || bytes.starts_with(b"-p=")
            || bytes.starts_with(b"--print=")
        {
            return true;
        }
    }
    let Some(target) = stdin else {
        return false;
    };
    !(target.starts_with("/dev/pts/")
        || target.starts_with("/dev/tty")
        || target == "/dev/console"
        || target == "/dev/ptmx")
}


pub const NODE_FIELDS: [&str; 8] = [
    "seat",
    "pid",
    "starttime",
    "session",
    "home",
    "session_via",
    "child",
    "headless",
];


// ---------------------------------------------------------------------------------------------
// The walk. The thin reader, over a [`ProcFs`] so classification is testable without /proc.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    pub comm: String,
    pub ppid: i32,
    pub starttime: u64,
    pub session: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdKind {
    Fifo,
    Socket,
    Regular,
    Char,
    Other,
}

/// The process facts the census reads. A real implementation reads `/proc`; a test one answers from
/// memory, so every classification is proven without touching a filesystem.
pub trait ProcFs {
    /// `/proc`'s entries, or the reason the listing failed.
    fn list(&self) -> io::Result<Vec<String>>;
    fn stat(&self, pid: i32) -> io::Result<Option<Stat>>;
    /// [`ProcFs::stat`] and the program image's stamp from the same read: `env_start` (field 50), which every `execve`
    /// moves (stack ASLR) while pid, starttime, comm and exe can all stay. 0 when this reader cannot tell.
    fn stat_exec(&self, pid: i32) -> io::Result<Option<(Stat, u64)>> {
        Ok(self.stat(pid)?.map(|stat| (stat, 0)))
    }
    /// `readlink(/proc/<pid>/<name>)` — `exe`, `cwd`, `fd/0`.
    fn link(&self, pid: i32, name: &str) -> io::Result<String>;
    /// `read(/proc/<pid>/<name>)` — `cmdline`, `environ`.
    fn file(&self, pid: i32, name: &str) -> io::Result<Vec<u8>>;
    /// The kind of `/proc/<pid>/fd/<fd>`, for the waiter sink proof.
    fn fd_kind(&self, pid: i32, fd: u32) -> io::Result<FdKind>;
    /// Does `/proc/<pid>` still exist?
    fn exists(&self, pid: i32) -> bool;
    fn owned(&self, pid: i32) -> io::Result<bool>;
    /// Whether `pid` holds the `/dev/ptmx` master fd for `pts` (`/dev/pts/<N>`), via `/proc/<pid>/fd` + `fdinfo`.
    /// `Err` when the fd listing (or a master's fdinfo) would not read: no answer, never a held or unheld master.
    /// A reader that cannot look (a test double, a source with no fd table) answers `Unsupported`: UNKNOWN, never false.
    fn holds_pty_master(&self, _pid: i32, _pts: &str) -> io::Result<bool> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    /// The procfs root this reader inspects, when backed by a real `/proc` tree, so sibling callers
    /// share the same positive waiter PID hint scope while synthetic test doubles stay isolated.
    fn root_hint(&self) -> Option<&std::path::Path> {
        None
    }
}

/// Whether a process whose `/proc/<pid>/environ` returned `PermissionDenied` (Linux `PR_SET_DUMPABLE=0`,
/// e.g. `systemd --user`, `(sd-pam)`, `ssh-agent`, `sshd-session`, `zypak-sandbox`) is proven not to be a
/// harness, shell, opaque runtime, waiter, or known family CLI. Any error reading `stat` or any matching
/// comm fails closed so an unreadable harness or tool environ is never silently skipped.
fn skip_nondumpable_environ(proc: &dyn ProcFs, pid: i32, options: &WalkOptions) -> Result<bool, String> {
    let stat = match proc.stat(pid) {
        Ok(Some(stat)) => stat,
        Ok(None) => return Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => return Ok(true),
        Err(e) => return Err(format!("pid {pid}'s stat would not read ({})", e.kind())),
    };
    let cmdline_words = match read_cmdline(proc, pid) {
        Ok(Some(words)) => words,
        Ok(None) => return Ok(true),
        Err(e) => return Err(format!("pid {pid}'s cmdline would not read ({})", e.kind())),
    };
    let exe = proc.link(pid, "exe").ok();
    let kind = classify(&stat.comm, exe.as_deref(), cmdline_words.first().map(String::as_str), &options.vendored);
    let comm = stat.comm.as_str();
    let known_family = crate::recipe::FAMILIES.iter().filter_map(|f| f.cli).any(|c| c == comm);
    Ok(kind == Kind::Other
        && !SHELL_COMMS.contains(&comm)
        && !opaque_comm(comm)
        && !WAITER_COMMS.contains(&comm)
        && !known_family)
}

/// Hard cap on [`NamedEnvCache`] entries (matches `WalkOptions::default().max_pids`).
pub const NAMED_ENV_CACHE_CAP: usize = 16_384;

/// Bounded per-process cache of `FLEET_CHAT_NAME` from `/proc/<pid>/environ`, keyed by `(pid, starttime, comm)`.
/// Revalidated via `/proc/<pid>/stat` (~150 B vs 7-25 KiB `environ`) and pruned to live PIDs on every pass.
#[derive(Debug, Default, Clone)]
pub struct NamedEnvCache {
    entries: BTreeMap<i32, (u64, String, Option<String>)>,
}

impl NamedEnvCache {
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub fn fill_reading(&self, reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
        let bytes: u64 = self.entries.values()
            .map(|(_, comm, name)| 64 + comm.capacity() as u64 + name.as_ref().map_or(0, |s| s.capacity() as u64))
            .sum();
        reading.entries(self.entries.len()).bytes(bytes).estimate()
    }
}

/// [`named_processes`] backed by a bounded [`NamedEnvCache`]: skips re-reading `/proc/<pid>/environ` when a live
/// owned process's `(pid, starttime, comm)` from `/proc/<pid>/stat` is unchanged since the prior pass. Fails closed
/// on every listing, ownership, stat, bound, or non-daemon environ error, and prunes exited PIDs at pass end.
pub fn named_processes_cached(
    proc: &dyn ProcFs,
    names: &BTreeSet<String>,
    options: &WalkOptions,
    cache: &mut NamedEnvCache,
) -> Result<BTreeMap<String, Vec<i32>>, String> {
    let mut out: BTreeMap<String, Vec<i32>> = BTreeMap::new();
    if names.is_empty() {
        return Ok(out);
    }
    let listed = proc.list().map_err(|e| format!("the process listing would not read ({})", e.kind()))?;
    let mut pids: Vec<i32> = listed.iter().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).filter_map(|n| n.parse().ok()).collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > options.max_pids {
        return Err(format!("the process name read exceeds the census bound: {} pids, more than {} pids in one pass", pids.len(), options.max_pids));
    }
    let mut next: BTreeMap<i32, (u64, String, Option<String>)> = BTreeMap::new();
    for pid in pids {
        match proc.owned(pid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => continue,
            Err(e) => return Err(format!("pid {pid}'s owner would not read ({})", e.kind())),
        }
        let stat = match proc.stat(pid) {
            Ok(Some(st)) => st,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => continue,
            Err(e) => return Err(format!("pid {pid}'s stat would not read ({})", e.kind())),
        };
        let found = if let Some((st_ticks, comm, cached_name)) = cache.entries.get(&pid)
            .filter(|(st_ticks, comm, _)| *st_ticks == stat.starttime && *comm == stat.comm)
        {
            let hit = cached_name.clone();
            if next.len() < NAMED_ENV_CACHE_CAP {
                next.insert(pid, (*st_ticks, comm.clone(), hit.clone()));
            }
            hit
        } else {
            let name = match proc.file(pid, "environ") {
                Ok(raw) => crate::wake::waiters::env_of(&raw).get("FLEET_CHAT_NAME").cloned(),
                Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => continue,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    if skip_nondumpable_environ(proc, pid, options)? {
                        None
                    } else {
                        return Err(format!("pid {pid}'s environ would not read ({})", e.kind()));
                    }
                }
                Err(e) => return Err(format!("pid {pid}'s environ would not read ({})", e.kind())),
            };
            if next.len() < NAMED_ENV_CACHE_CAP {
                next.insert(pid, (stat.starttime, stat.comm, name.clone()));
            }
            name
        };
        if let Some(name) = found.filter(|n| names.contains(n)) {
            out.entry(name).or_default().push(pid);
        }
    }
    cache.entries = next;
    Ok(out)
}

/// The pids whose own environ names one of `names` as its seat (`FLEET_CHAT_NAME`), whatever the walk would class them.
pub fn named_processes(proc: &dyn ProcFs, names: &BTreeSet<String>, options: &WalkOptions) -> Result<BTreeMap<String, Vec<i32>>, String> {
    let mut out: BTreeMap<String, Vec<i32>> = BTreeMap::new();
    if names.is_empty() {
        return Ok(out);
    }
    let listed = proc.list().map_err(|e| format!("the process listing would not read ({})", e.kind()))?;
    let mut pids: Vec<i32> = listed.iter().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).filter_map(|n| n.parse().ok()).collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > options.max_pids {
        return Err(format!("the process name read exceeds the census bound: {} pids, more than {} pids in one pass", pids.len(), options.max_pids));
    }
    for pid in pids {
        match proc.owned(pid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => continue,
            Err(e) => return Err(format!("pid {pid}'s owner would not read ({})", e.kind())),
        }
        let raw = match proc.file(pid, "environ") {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => continue,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                if skip_nondumpable_environ(proc, pid, options)? {
                    continue;
                }
                return Err(format!("pid {pid}'s environ would not read ({})", e.kind()));
            }
            Err(e) => return Err(format!("pid {pid}'s environ would not read ({})", e.kind())),
        };
        if let Some(name) = crate::wake::waiters::env_of(&raw).get("FLEET_CHAT_NAME").filter(|n| names.contains(*n)) {
            out.entry(name.clone()).or_default().push(pid);
        }
    }
    Ok(out)
}

/// Resolver mapping `(pid, session)` to a pane handle when a process environ carries no `ORCA_TERMINAL_HANDLE`.
pub type PaneResolver = std::sync::Arc<dyn Fn(i32, Option<i32>) -> Option<String> + Send + Sync>;

/// The bounds and bindings one walk uses. Every bound is a value, so a runaway `/proc` is a named skip,
/// never a silent truncation and never a slow call.
#[derive(Clone)]
pub struct WalkOptions {
    pub vendored: BTreeSet<String>,
    pub state_dir: Option<std::path::PathBuf>,
    pub global_dir: Option<std::path::PathBuf>,
    /// The most pids one pass reads. Past it, the rest are a named skip.
    pub max_pids: usize,
    /// The pane name a pid sits in, read from the pane host itself rather than only from its environ (`ORCA_TERMINAL_HANDLE`).
    ///
    /// It is handed `(pid, session)`, the process and the leader of the session it sits in (the walk's own
    /// `/proc/<pid>/stat` read): a tmux pane's shell LEADS its session and the seat's claude is a descendant
    /// of it, so a resolver matching only the pane's leader pid names no pane for the seat's own process.
    pub pane_of: Option<PaneResolver>,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            vendored: BTreeSet::new(),
            state_dir: None,
            global_dir: None,
            max_pids: 100_000,
            pane_of: None,
        }
    }
}

fn waiter_wrappers(global_dir: Option<&std::path::Path>) -> Vec<String> {
    if global_dir.is_none() { return Vec::new(); }
    WAITER_WRAPPERS.iter().map(|s| (*s).to_owned()).collect()
}

/// Hard cap on [`WalkPidCache`] entries for `/proc`.
pub const WALK_PID_CACHE_CAP: usize = 4_096;

/// Immutable env fields extracted once per `(pid, starttime, comm, exe)` from a non-empty `/proc/<pid>/environ`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WalkPidEnv {
    seat: Option<String>,
    claude_config_dir: Option<String>,
    codex_home: Option<String>,
    home: Option<String>,
    family_env: Option<String>,
    pane_env: Option<String>,
    /// Pane handle stamped by [`crate::host::headless::Headless::start`] (`FLEET_HEADLESS_HANDLE`).
    headless_pane: Option<String>,
    waiter_seat: Option<String>,
    /// Its start carried [`HELPER_AGENT_ENV`]: a headless helper of its seat.
    helper: bool,
    /// The words that place the process in a fleet home ([`environ_home`]), as it carries them: whose home that is depends
    /// on the look, so the answer is never held here.
    fleet_words: BTreeMap<String, String>,
}

impl WalkPidEnv {
    fn from_env(env: &BTreeMap<String, String>) -> Self {
        let waiter_seat = crate::wake::waiters::SEAT_ENV
            .iter()
            .find_map(|key| env.get(*key).filter(|v| !v.is_empty()).cloned());
        Self {
            seat: env.get("FLEET_CHAT_NAME").cloned(),
            claude_config_dir: env.get("CLAUDE_CONFIG_DIR").cloned(),
            codex_home: env.get("CODEX_HOME").cloned(),
            home: env.get("HOME").cloned(),
            family_env: env.get(FAMILY_ENV).filter(|f| !f.is_empty()).cloned(),
            pane_env: env.get(PANE_ENV).filter(|p| !p.is_empty()).cloned(),
            headless_pane: env.get(HEADLESS_HANDLE_ENV).filter(|p| !p.is_empty()).cloned(),
            waiter_seat,
            helper: env.get(HELPER_AGENT_ENV).is_some_and(|a| !a.trim().is_empty()),
            fleet_words: env.iter().filter(|(key, _)| fleetd_infra::fabhome::HOME_ENV.contains(&key.as_str()) || matches!(key.as_str(), "FLEETD_SOCK" | "HOME"))
                .map(|(key, value)| (key.clone(), value.clone())).collect(),
        }
    }

    fn resolve_home(&self, provider: &str) -> (Option<String>, Option<&'static str>) {
        let Some(&(_, key, suffix)) = HOME_KEYS.iter().find(|(name, _, _)| *name == provider) else {
            return (None, None);
        };
        let specific = match key {
            "CLAUDE_CONFIG_DIR" => self.claude_config_dir.as_ref(),
            "CODEX_HOME" => self.codex_home.as_ref(),
            _ => None,
        };
        let (raw, source) = match specific {
            Some(value) => (Some(value.clone()), Some(key)),
            None => match self.home.as_deref() {
                Some(home) if !home.is_empty() => (Some(format!("{home}/{suffix}")), Some("HOME")),
                _ => (None, None),
            },
        };
        match raw {
            Some(value) if !value.is_empty() && !value.contains('\0') && value.starts_with('/') => (Some(value), source),
            _ => (None, None),
        }
    }

    fn heap_bytes(&self) -> u64 {
        [&self.seat, &self.claude_config_dir, &self.codex_home, &self.home, &self.family_env, &self.pane_env, &self.waiter_seat]
            .into_iter()
            .map(|opt| opt.as_ref().map_or(0, |s| s.capacity() as u64))
            .sum::<u64>()
            + self.fleet_words.iter().map(|(key, value)| (key.capacity() + value.capacity()) as u64 + 48).sum::<u64>()
            + 192
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WalkPidEntry {
    starttime: u64,
    exec_stamp: u64,
    comm: String,
    exe: Option<String>,
    cmdline: Option<Vec<String>>,
    env: Option<WalkPidEnv>,
}

/// Bounded per-process cache for [`walk`]: skips re-reading `/proc/<pid>/cmdline` and `/proc/<pid>/environ`
/// when a live owned process's `(pid, starttime, exec stamp, comm, exe)` is unchanged since the prior pass
/// ([`ProcFs::stat_exec`]: a program that execs itself, or a fork seen before its exec, keeps the other four).
/// Never caches mutable fields (`cwd`, `fd/0`, `ppid`, `session`, `pane_of`, `waiter_sink`) or failed/empty reads;
/// prunes exited PIDs at the end of every pass.
#[derive(Debug, Default, Clone)]
pub struct WalkPidCache {
    entries: BTreeMap<i32, WalkPidEntry>,
}

impl WalkPidCache {
    pub fn len(&self) -> usize { self.entries.len() }
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub fn fill_reading(&self, reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
        let bytes: u64 = self.entries.values().map(WalkPidEntry::heap_bytes).sum();
        reading.entries(self.entries.len()).bytes(bytes).estimate()
    }
}

impl WalkPidEntry {
    fn heap_bytes(&self) -> u64 {
        let cmd_bytes: u64 = self.cmdline.as_ref().map_or(0, |v| {
            (v.capacity() * std::mem::size_of::<String>()) as u64
                + v.iter().map(|s| s.capacity() as u64).sum::<u64>()
        });
        96 + self.comm.capacity() as u64
            + self.exe.as_ref().map_or(0, |s| s.capacity() as u64)
            + cmd_bytes
            + self.env.as_ref().map_or(0, WalkPidEnv::heap_bytes)
    }
}

static WALK_PID_CACHE: std::sync::OnceLock<std::sync::Mutex<WalkPidCache>> =
    std::sync::OnceLock::new();

fn walk_pid_cache() -> &'static std::sync::Mutex<WalkPidCache> {
    WALK_PID_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "seats.census.walk_pid_cache",
                "census.rs:WALK_PID_CACHE",
                "bounded (pid, starttime, comm, exe) cmdline/environ cache for /proc census::walk",
            )
            .bound(WALK_PID_CACHE_CAP);
            let Some(held) = WALK_PID_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| c.fill_reading(r))])
        });
        std::sync::Mutex::new(WalkPidCache::default())
    })
}

/// The fleet home a look serves: the one its `global_dir` lies in (`<home>/_global`, or a state root under it). None
/// for a look bound to no fleet home, which has nothing to tell another home's process by.
fn own_fleet_home(global_dir: Option<&std::path::Path>) -> Option<&std::path::Path> {
    global_dir?.ancestors().find(|dir| dir.ends_with("_global"))?.parent()
}

/// The fleet home a process serves, against the one a look serves.
enum Serves {
    Ours,
    /// Another fleet home of this box, or the process has gone: no waiter and no process of a seat here.
    Other,
    /// Its home would not read, with the reason: never proven this home's, never an absence.
    Unread(String),
}

/// Whose a socket is: a fleet home holds its own.
fn socket_home(sock: &str, own: &std::path::Path) -> Serves {
    use std::path::Path;
    if !Path::new(sock).is_absolute() {
        return Serves::Unread(format!("its socket {sock} is no absolute path, so its fleet home is not told"));
    }
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if real(Path::new(sock)).starts_with(real(own)) { Serves::Ours } else { Serves::Other }
}

/// The fleet home an environ names, as the client resolves it (go/client PROTOCOL.md): [`fleetd_infra::fabhome::named`]'s,
/// else `FLEETD_SOCK`'s, else `$HOME/.fleet`; and whether that last default named it.
fn environ_home(env: &BTreeMap<String, String>, own: &std::path::Path) -> (Serves, bool) {
    use std::path::Path;
    let set = |name: &str| env.get(name).filter(|value| !value.is_empty());
    let named = fleetd_infra::fabhome::named(&|name| env.get(name).cloned());
    if named.is_empty() && !fleetd_infra::fabhome::HOME_ENV.iter().any(|name| env.contains_key(*name)) {
        if let Some(sock) = set("FLEETD_SOCK") { return (socket_home(sock, own), false); }
    }
    let user = set("HOME").map(Path::new);
    let home = match (named.as_str(), user) {
        ("", Some(user)) => user.join(fleetd_infra::fabhome::FLEET_ROOT),
        ("", None) => return (Serves::Unread("its environ names no fleet home and no HOME".to_owned()), true),
        (named, user) => match (named.strip_prefix("~/"), user) {
            (Some(rest), Some(user)) => user.join(rest),
            _ => named.into(),
        },
    };
    let serves = if !home.is_absolute() {
        Serves::Unread(format!("its fleet home {} is no absolute path", home.display()))
    } else if crate::rehome::same_dir(&home, own) { Serves::Ours } else { Serves::Other };
    (serves, named.is_empty())
}

/// The fleet home a harness that carries a seat's name serves. A start hands every seat its `FLEET_HOME`, and a CLI may be
/// given a `HOME` of its own, so the default of another `HOME` alone proves no other fleet home.
fn harness_home(env: &BTreeMap<String, String>, own: &std::path::Path) -> Serves {
    match environ_home(env, own) {
        (Serves::Other, true) => Serves::Unread("its environ names no fleet home, and its HOME's is not this one".to_owned()),
        (serves, _) => serves,
    }
}

/// Whether a waiter waits on the fleet home `own`. The walk sees every process of the box and one box runs several homes
/// (the live one, a staging run, a test's front beside it), each free to hold a seat of the same name, so a name alone
/// never makes a waiter this seat's. The home is the one the client dials by: `--sock`, else its environ's ([`environ_home`]).
fn waiter_home(proc: &dyn ProcFs, pid: i32, argv: &[String], own: &std::path::Path) -> Serves {
    use crate::wake::waiters::{self, Flag};
    if let Some(Flag::Word(sock)) = waiters::words(argv).and_then(|words| waiters::parse(&words).0.remove("sock")).filter(|flag| *flag != Flag::Word(String::new())) {
        return socket_home(&sock, own);
    }
    match proc.file(pid, "environ") {
        Ok(raw) if !raw.is_empty() => environ_home(&waiters::env_of(&raw), own).0,
        _ if !proc.exists(pid) => Serves::Other,
        Ok(_) => Serves::Unread("its environ was empty, so its fleet home is not told".to_owned()),
        Err(err) => Serves::Unread(format!("its environ would not read, so its fleet home is not told: {err}")),
    }
}

/// A waiter whose sink wakes, or would not read, is its seat's only when it waits on the fleet home `global_dir` lies in.
fn waiter_verdict(proc: &dyn ProcFs, pid: i32, argv: &[String], sink: Sink, global_dir: Option<&std::path::Path>) -> Sink {
    let Some(own) = own_fleet_home(global_dir).filter(|_| sink != Sink::Deaf) else { return sink };
    match waiter_home(proc, pid, argv, own) {
        Serves::Ours => sink,
        Serves::Other => Sink::Deaf,
        Serves::Unread(why) => Sink::Unknown(why),
    }
}

/// One process whose argv reads as a seat's beacon, held until the seats' own processes are known.
struct PendingWaiter { pid: i32, seat: String, follower: bool, session: i32, argv: Vec<String> }

pub fn walk(proc: &dyn ProcFs, options: &WalkOptions) -> Census {
    if proc.root_hint() == Some(std::path::Path::new("/proc")) {
        let mut local = walk_pid_cache()
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        let census = walk_with_pid_cache(proc, options, &mut local);
        if let Ok(mut g) = walk_pid_cache().lock() {
            *g = local;
        }
        return census;
    }
    walk_inner(proc, options, None)
}

/// [`walk`] backed by an explicit caller-owned [`WalkPidCache`].
pub fn walk_with_pid_cache(proc: &dyn ProcFs, options: &WalkOptions, cache: &mut WalkPidCache) -> Census {
    walk_inner(proc, options, Some(cache))
}

fn walk_inner(proc: &dyn ProcFs, options: &WalkOptions, cache: Option<&mut WalkPidCache>) -> Census {
    let mut census = Census::default();
    let names = match proc.list() {
        Ok(names) => names,
        Err(err) => {
            census.sources.insert(Source::ProcListing, SourceState::Unreadable(format!("the process table could not be listed: {err}")));
            return census;
        }
    };
    let mut pids: Vec<i32> = names.iter().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).filter_map(|n| n.parse().ok()).collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > options.max_pids {
        let dropped = pids.len() - options.max_pids;
        pids.truncate(options.max_pids);
        census.skipped.push(Skip { what: "processes past the read bound".to_owned(), count: dropped, why: format!("more than {} pids in one pass", options.max_pids) });
    }

    let mut failed: BTreeSet<i32> = BTreeSet::new();
    let mut stats: BTreeMap<i32, (i32, u64)> = BTreeMap::new();
    let mut rows = Vec::new();
    let mut pending_waiters: Vec<PendingWaiter> = Vec::new();
    let own_home = own_fleet_home(options.global_dir.as_deref());
    // Each harness that carries a seat's name and is not proven this home's, with why it is not (None: another home's).
    let mut strangers: BTreeMap<i32, Option<String>> = BTreeMap::new();
    // Processes whose cmdline was already read (harnesses, opaque runtimes, waiter comms) plus deferred
    // non-harness owned processes whose cmdline is only needed if they are direct children of a pending waiter
    // while `seats.waiter_wrappers` is non-empty (avoids reading multi-MB `/proc/<pid>/cmdline` of unrelated
    // processes like `ssh` on every walk).
    let mut proc_rows: Vec<(i32, i32, Vec<String>, Option<String>)> = Vec::new();
    let mut deferred_children: Vec<(i32, i32, Option<String>)> = Vec::new();
    let session_config = crate::sessions::SessionConfig::default();
    let prev = cache.as_ref().map(|c| &c.entries);
    let mut next: BTreeMap<i32, WalkPidEntry> = BTreeMap::new();
    let track_cache = cache.is_some();
    for &pid in &pids {
        let (stat, exec_stamp) = match proc.stat_exec(pid) {
            Ok(Some(read)) => read,
            Ok(None) => continue, // proven gone: an answer, not an error.
            Err(err) => {
                census.fail(Source::Stat, format!("pid {pid} stat would not read: {err}"));
                failed.insert(pid);
                continue;
            }
        };
        stats.insert(pid, (stat.ppid, stat.starttime));
        match proc.owned(pid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => continue,
            Err(err) => {
                census.fail(
                    Source::Stat,
                    format!("pid {pid} owner would not read: {err}"),
                );
                failed.insert(pid);
                continue;
            }
        }
        let exe = proc.link(pid, "exe").ok();
        let hit = prev
            .and_then(|m| m.get(&pid))
            .filter(|e| e.starttime == stat.starttime && e.exec_stamp == exec_stamp && e.comm == stat.comm && e.exe == exe);
        let mut cached_cmdline: Option<Vec<String>> = hit.and_then(|e| e.cmdline.clone());
        let mut cached_env: Option<WalkPidEnv> = hit.and_then(|e| e.env.clone());
        let mut cmdline_words: Option<Vec<String>> = if opaque_comm(&stat.comm) {
            if let Some(words) = cached_cmdline.clone() {
                Some(words)
            } else {
                match read_cmdline(proc, pid) {
                    Ok(Some(words)) => {
                        cached_cmdline = Some(words.clone());
                        Some(words)
                    }
                    Ok(None) => continue,
                    Err(err) => {
                        census.fail(Source::Cmdline, format!("pid {pid} cmdline would not read: {err}"));
                        failed.insert(pid);
                        continue;
                    }
                }
            }
        } else {
            None
        };
        let kind = classify(
            &stat.comm,
            exe.as_deref(),
            cmdline_words.as_deref().and_then(|w| w.first().map(String::as_str)),
            &options.vendored,
        );
        match kind {
            Kind::Unread => {
                census.fail(Source::Exe, format!("pid {pid} exe would not read"));
                failed.insert(pid);
                continue;
            }
            Kind::Other => {
                if WAITER_COMMS.contains(&stat.comm.as_str()) {
                    let words = match cmdline_words.take().or_else(|| cached_cmdline.clone()) {
                        Some(words) => words,
                        None => match read_cmdline(proc, pid) {
                            Ok(Some(words)) => {
                                cached_cmdline = Some(words.clone());
                                words
                            }
                            Ok(None) => continue,
                            Err(err) => {
                                census.fail(
                                    Source::Cmdline,
                                    format!("pid {pid} cmdline would not read: {err}"),
                                );
                                failed.insert(pid);
                                continue;
                            }
                        },
                    };
                    if let Some((seat, follower)) = waiter_candidate_cached(proc, pid, &words, &mut cached_env) {
                        pending_waiters.push(PendingWaiter { pid, seat, follower, session: stat.session, argv: words.clone() });
                    }
                    if track_cache && next.len() < WALK_PID_CACHE_CAP && (cached_cmdline.is_some() || cached_env.is_some()) {
                        next.insert(pid, WalkPidEntry {
                            starttime: stat.starttime,
                            exec_stamp,
                            comm: stat.comm,
                            exe: exe.clone(),
                            cmdline: cached_cmdline,
                            env: cached_env,
                        });
                    }
                    proc_rows.push((pid, stat.ppid, words, exe));
                } else if let Some(words) = cmdline_words {
                    if track_cache && next.len() < WALK_PID_CACHE_CAP {
                        next.insert(pid, WalkPidEntry {
                            starttime: stat.starttime,
                            exec_stamp,
                            comm: stat.comm,
                            exe: exe.clone(),
                            cmdline: Some(words.clone()),
                            env: cached_env,
                        });
                    }
                    proc_rows.push((pid, stat.ppid, words, exe));
                } else {
                    deferred_children.push((pid, stat.ppid, exe));
                }
                continue;
            }
            _ => {}
        }
        let cmdline_words = match cmdline_words.or_else(|| cached_cmdline.clone()) {
            Some(words) => words,
            None => match read_cmdline(proc, pid) {
                Ok(Some(words)) => {
                    cached_cmdline = Some(words.clone());
                    words
                }
                Ok(None) => continue,
                Err(err) => {
                    census.fail(Source::Cmdline, format!("pid {pid} cmdline would not read: {err}"));
                    failed.insert(pid);
                    continue;
                }
            },
        };
        proc_rows.push((pid, stat.ppid, cmdline_words.clone(), exe.clone()));
        let env_entry = if cached_env.is_some() {
            cached_env.clone()
        } else {
            match proc.file(pid, "environ") {
                Ok(raw) if !raw.is_empty() => {
                    let parsed = WalkPidEnv::from_env(&crate::wake::waiters::env_of(&raw));
                    cached_env = Some(parsed.clone());
                    Some(parsed)
                }
                // An empty environ is the exec window, not an absent seat: re-read next pass, UNKNOWN now.
                Ok(_) => {
                    let why = format!("pid {pid} environ was empty");
                    census.fail(Source::Environ, why.clone());
                    failed.insert(pid);
                    census.env_unreadable.push((pid, why, kind.clone()));
                    None
                }
                Err(err) => {
                    let why = format!("pid {pid} environ would not read: {err}");
                    census.fail(Source::Environ, why.clone());
                    failed.insert(pid);
                    census.env_unreadable.push((pid, why, kind.clone()));
                    None
                }
            }
        };
        let (seat, home, attribution, family_env, pane_env, headless_pane, helper) = match env_entry {
            Some(pe) => {
                let provider = if kind == Kind::Codex { "codex" } else { "anthropic" };
                if let (Some(own), true) = (own_home, pe.seat.as_deref().is_some_and(|s| !s.is_empty())) {
                    match harness_home(&pe.fleet_words, own) {
                        Serves::Ours => {}
                        Serves::Other => { strangers.insert(pid, None); }
                        Serves::Unread(why) => { strangers.insert(pid, Some(why)); }
                    }
                }
                let (home, source) = if kind == Kind::Vendor {
                    (None, None)
                } else {
                    pe.resolve_home(provider)
                };
                if home.is_none() && kind != Kind::Vendor {
                    census.fail(Source::Environ, format!("pid {pid} home unproven"));
                    failed.insert(pid);
                }
                let attribution = if kind == Kind::Vendor {
                    "n/a"
                } else {
                    match source {
                        Some(key) if key == HOME_KEYS.iter().find(|(p, _, _)| *p == provider).map(|(_, k, _)| *k).unwrap_or("") => "env",
                        Some("HOME") => "default",
                        _ => "home-unproven",
                    }
                };
                (pe.seat, home, attribution, pe.family_env, pe.pane_env, pe.headless_pane, pe.helper)
            }
            None => (None, None, "environ-unreadable", None, None, None, false),
        };
        if track_cache && next.len() < WALK_PID_CACHE_CAP {
            next.insert(pid, WalkPidEntry {
                starttime: stat.starttime,
                exec_stamp,
                comm: stat.comm.clone(),
                exe,
                cmdline: Some(cmdline_words.clone()),
                env: cached_env,
            });
        }
        let cwd = match proc.link(pid, "cwd") {
            Ok(cwd) => Some(cwd),
            Err(err) => {
                census.fail(Source::Cwd, format!("pid {pid} cwd would not read: {err}"));
                failed.insert(pid);
                None
            }
        };
        let stdin = proc.link(pid, "fd/0").ok();
        let session = match (&kind, &home, &cwd) {
            (Kind::Anthropic, Some(home_dir), Some(_)) => {
                use crate::sessions::SessionLookup;
                let start = stat.starttime.to_string();
                let hook = options.state_dir.as_deref().map(|dir| {
                    crate::sessions::hook_session(dir, pid.unsigned_abs(), &start, &session_config)
                });
                match hook {
                    Some(SessionLookup::Found(info)) => Some(info.session_id),
                    Some(SessionLookup::Unreadable(why)) => {
                        census.fail(Source::HookSession, format!("pid {pid} hook session would not read: {why}"));
                        None
                    }
                    None | Some(SessionLookup::Absent | SessionLookup::Empty) => {
                        use crate::sessions::OwnPidLookup;
                        let own = match own_pid_from_proc(proc, pid, &session_config) {
                            OwnPidLookup::Resolved(own) => Some(own),
                            OwnPidLookup::Absent => Some(crate::sessions::OwnPid {
                                pid: pid.unsigned_abs(),
                                namespace: None,
                            }),
                            OwnPidLookup::Unreadable(why) => {
                                census.fail(Source::Status, why);
                                failed.insert(pid);
                                None
                            }
                        };
                        match own.map(|own| {
                            crate::sessions::harness_session_with_own_pid(
                                std::path::Path::new(home_dir),
                                &own,
                                &start,
                                &session_config,
                            )
                        }) {
                            Some(SessionLookup::Found(info)) => Some(info.session_id),
                            None | Some(SessionLookup::Absent | SessionLookup::Empty) => None,
                            Some(SessionLookup::Unreadable(why)) => {
                                census.fail(Source::HarnessSession, format!("pid {pid} harness session would not read: {why}"));
                                None
                            }
                        }
                    }
                }
            }
            (Kind::Vendor | Kind::Codex, _, _) => {
                use crate::sessions::SessionLookup;
                let start = stat.starttime.to_string();
                let hook = options.state_dir.as_deref().map(|dir| {
                    crate::sessions::hook_session(dir, pid.unsigned_abs(), &start, &session_config)
                });
                match hook {
                    Some(SessionLookup::Found(info)) => Some(info.session_id),
                    Some(SessionLookup::Unreadable(why)) => {
                        census.fail(Source::HookSession, format!("pid {pid} hook session would not read: {why}"));
                        None
                    }
                    None | Some(SessionLookup::Absent | SessionLookup::Empty) => None,
                }
            }
            _ => None,
        };
        rows.push(Row {
            pid,
            ppid: stat.ppid,
            starttime: stat.starttime,
            comm: stat.comm,
            cli: cli_word(&kind),
            kind,
            seat,
            home,
            attribution,
            session_via: session.as_ref().map(|_| "harness"),
            session,
            family_env,
            session_shared: false,
            harness_pid: None,
            cwd,
            pane: pane_env
                .or_else(|| headless_pane.clone())
                .or_else(|| options.pane_of.as_ref().and_then(|pane_of| pane_of(pid, (stat.session > 0).then_some(stat.session)))),
            leader: (stat.session > 0).then_some(stat.session),
            parent_pid: None,
            headless: headless(&cmdline_words, if headless_pane.is_some() && !helper { None } else { stdin.as_deref() }),
            // A headless helper is its seat's child agent, as its hooks read it ([`HELPER_AGENT_ENV`]): fleetd starts it, so
            // no harness stands above it for [`ancestry`] to find, and every reader of a seat's main took it for one.
            child: helper,
        });
    }
    if let Some(cache) = cache {
        cache.entries = next;
    }
    ancestry(&mut rows, &stats, &mut failed);
    nested(&mut rows);
    shared(&mut rows);
    // A seat name is one fleet home's: a harness of another home, or of one that did not read, is no process of a seat here.
    // Its row says so in the seat's place, so no reader takes it for this home's seat, nor for a process no seat names.
    let mut foreign: BTreeSet<i32> = BTreeSet::new();
    for row in rows.iter_mut().filter(|r| !r.child) {
        let (Some(why), Some(seat)) = (strangers.remove(&row.pid), row.seat.clone()) else { continue };
        foreign.insert(row.pid);
        match why {
            None => {
                row.seat = Some(format!("{seat} (another fleet home's)"));
                census.other_homes.entry(seat).or_default().push(row.pid);
            }
            Some(why) => {
                row.seat = Some(format!("{seat} (fleet home unproven)"));
                census.homes_unproven.entry(seat).or_default().push((row.pid, why));
            }
        }
    }
    let main_seat: BTreeMap<i32, String> = rows.iter().filter(|r| !r.child && !foreign.contains(&r.pid)).filter_map(|r| Some((r.pid, r.seat.clone()?))).collect();
    for row in &rows {
        let seat = main_seat.get(if row.child { &row.ppid } else { &row.pid });
        if let Some(seat) = seat.filter(|s| !s.is_empty()) {
            if !row.headless { census.by_seat.entry(seat.clone()).or_default().push(row.pid); }
        }
    }
    for pids in census.by_seat.values_mut() { pids.sort_unstable(); }
    if !pending_waiters.is_empty() {
        let wrappers = waiter_wrappers(options.global_dir.as_deref());
        if !wrappers.is_empty() {
            let waiter_pids: BTreeSet<i32> = pending_waiters.iter().map(|w| w.pid).collect();
            for (pid, ppid, exe) in deferred_children {
                if waiter_pids.contains(&ppid) {
                    match read_cmdline(proc, pid) {
                        Ok(Some(words)) => proc_rows.push((pid, ppid, words, exe)),
                        Ok(None) => {}
                        Err(err) => {
                            census.fail(
                                Source::Cmdline,
                                format!("pid {pid} cmdline would not read: {err}"),
                            );
                            failed.insert(pid);
                        }
                    }
                }
            }
            let wrapped: BTreeSet<i32> =
                crate::wake::waiters::wrapping(&proc_rows, &wrappers).into_iter().collect();
            pending_waiters.retain(|w| !wrapped.contains(&w.pid));
        }
    }
    let beacon_pids: Vec<i32> = pending_waiters.iter().map(|w| w.pid).collect();
    for PendingWaiter { pid, seat, follower, session, argv } in pending_waiters {
        // A seat's name is one name whatever its case: its waiter is filed under the running seat's own spelling, where
        // every reader of `waiters` looks.
        let running = census.by_seat.iter().find(|(k, _)| k.eq_ignore_ascii_case(&seat));
        let (seat, seat_pids) = running.map_or((seat, &[][..]), |(k, v)| (k.clone(), v.as_slice()));
        match waiter_verdict(proc, pid, &argv, waiter_sink(proc, pid, follower, session, seat_pids), options.global_dir.as_deref()) {
            Sink::Wakes => census.waiters.entry(seat).or_default().push(pid),
            Sink::Unknown(why) => census.waiters_unproven.entry(seat).or_default().push((pid, why)),
            Sink::Deaf => {}
        }
    }
    census.waiter_lineage = waiter_lineage(&beacon_pids, &stats, &rows);
    census.rows = rows;
    census.unclassified = failed.into_iter().collect();
    census
}

/// Resolve `(inner_pid, namespace)` through `proc` so `census::walk` respects custom `RealProc::root` and never
/// touches host `/proc` under an in-memory `ProcFs` double. Never collapses status read or `NSpid:` parse errors
/// into `OwnPid { pid, namespace: None }`.
fn own_pid_from_proc(
    proc: &dyn ProcFs,
    pid: i32,
    config: &crate::sessions::SessionConfig,
) -> crate::sessions::OwnPidLookup {
    use crate::sessions::{OwnPid, OwnPidLookup};
    let pid_u32 = pid.unsigned_abs();
    let raw = match proc.file(pid, &config.proc_status_file) {
        Ok(raw) => raw,
        Err(err) if is_pid_gone(&err) => return OwnPidLookup::Absent,
        Err(err) => {
            return OwnPidLookup::Unreadable(format!("pid {pid} status would not read: {err}"));
        }
    };
    let inner = match crate::sessions::inner_nspid(pid_u32, &raw, &config.nspid_prefix) {
        Ok(Some(inner)) => inner,
        Ok(None) => return OwnPidLookup::Resolved(OwnPid { pid: pid_u32, namespace: None }),
        Err(why) => return OwnPidLookup::Unreadable(format!("pid {pid} status malformed: {why}")),
    };
    let namespace = match proc.link(pid, &config.proc_ns_pid_rel) {
        Ok(link) => link,
        Err(err) => {
            return OwnPidLookup::Unreadable(format!("pid {pid} ns/pid would not read: {err}"));
        }
    };
    OwnPidLookup::Resolved(OwnPid { pid: inner, namespace: Some(namespace) })
}

fn cli_word(kind: &Kind) -> &'static str {
    match kind {
        Kind::Anthropic => "claude",
        Kind::Codex => "codex",
        _ => "vendor",
    }
}

/// A read of a pid's /proc entry that failed because the task is gone (ENOENT, or ESRCH from a task that exited under an
/// open entry): the pid holds and names nothing, which is an answer, not an unread pid.
pub fn is_pid_gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3)
}

fn split_cmdline_words(raw: &[u8]) -> Vec<String> {
    raw.split(|byte| *byte == 0)
        .filter(|word| !word.is_empty())
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect()
}

/// Read `/proc/<pid>/cmdline` without collapsing I/O failures into `[]`.
/// Returns `Ok(None)` only when the process vanished (`ENOENT`/`ESRCH` and `!proc.exists(pid)`),
/// `Ok(Some(words))` on a clean read, and `Err(err)` on any other failure.
fn read_cmdline(proc: &dyn ProcFs, pid: i32) -> io::Result<Option<Vec<String>>> {
    match proc.file(pid, "cmdline") {
        Ok(raw) => Ok(Some(split_cmdline_words(&raw))),
        Err(err) if is_pid_gone(&err) && !proc.exists(pid) => Ok(None),
        Err(err) => Err(err),
    }
}

fn waiter_candidate(proc: &dyn ProcFs, pid: i32, argv: &[String]) -> Option<(String, bool)> {
    waiter_candidate_cached(proc, pid, argv, &mut None)
}

fn waiter_candidate_cached(
    proc: &dyn ProcFs,
    pid: i32,
    argv: &[String],
    cached_env: &mut Option<WalkPidEnv>,
) -> Option<(String, bool)> {
    use crate::wake::waiters::{self, Flag};
    let words = waiters::words(argv)?;
    if !waiters::beacon(&words) {
        return None;
    }
    if let Some(Flag::Word(seat)) = waiters::parse(&words).0.get("seat") {
        if !seat.is_empty() {
            return Some((seat.clone(), waiters::follower(&words)));
        }
    }
    let seat = if let Some(ref pe) = *cached_env {
        pe.waiter_seat.clone()
    } else {
        let raw = proc.file(pid, "environ").ok()?;
        if raw.is_empty() {
            return None;
        }
        let pe = WalkPidEnv::from_env(&waiters::env_of(&raw));
        let found = pe.waiter_seat.clone();
        *cached_env = Some(pe);
        found
    };
    Some((seat?, waiters::follower(&words)))
}

pub fn seat_waiter(proc: &dyn ProcFs, seat: &str) -> io::Result<Option<(i32, u64)>> {
    seat_waiter_with_options(proc, seat, &WalkOptions::default())
}

/// `seat_waiter` with the walk's own bindings ([`WalkOptions::vendored`]): a vendor-cli seat's main (agy, devin) is a row only when the walk is told the registered vendor comms, so without them `by_seat` is empty, [`waiter_sink`] reads the terminal waiter DEAF, and a LIVE waiter answers as none — a false "No beacon armed" Stop hold.
pub fn seat_waiter_with_options(proc: &dyn ProcFs, seat: &str, options: &WalkOptions) -> io::Result<Option<(i32, u64)>> {
    seat_waiter_inner(proc, seat, None, options.global_dir.as_deref(), || std::borrow::Cow::Borrowed(options))
}

/// Like [`seat_waiter_with_options`], evaluating `options` lazily only when a candidate waiter
/// prints to a terminal (`FdKind::Char`) and actually requires a census walk for its pty sink proof. `global_dir` names
/// the fleet home every candidate must wait on ([`waiter_home`]), known without reading the register.
pub fn seat_waiter_with_lazy_options<F>(
    proc: &dyn ProcFs,
    global_dir: Option<&std::path::Path>,
    seat: &str,
    options: F,
) -> io::Result<Option<(i32, u64)>>
where
    F: FnOnce() -> WalkOptions,
{
    seat_waiter_inner(proc, seat, None, global_dir, || std::borrow::Cow::Owned(options()))
}

const WAITER_HINT_CACHE_MAX: usize = 256;

#[derive(Clone)]
struct WaiterHint {
    pid: i32,
    starttime: u64,
    /// For pty (`FdKind::Char`) waiters, the verified seat main `(pid, starttime, comm)` tuples;
    /// empty for direct `waiter_wakes` (pipe/socket/regular) waiters.
    mains: Vec<(i32, u64, String)>,
}

/// What a remembered answer is of: the process root, the fleet home the look serves ([`own_fleet_home`]) and the seat. One
/// process may look for more than one home, and a seat's name says nothing of its home.
type WaiterKey = (std::path::PathBuf, Option<std::path::PathBuf>, String);

#[derive(Default)]
struct WaiterHintCache {
    tick: u64,
    entries: std::collections::HashMap<WaiterKey, (u64, WaiterHint)>,
    order: BTreeMap<u64, WaiterKey>,
}

#[derive(Default)]
struct WaiterNegCache {
    entries: std::collections::HashMap<WaiterKey, std::time::Instant>,
}

static WAITER_HINT_CACHE: std::sync::OnceLock<std::sync::Mutex<WaiterHintCache>> =
    std::sync::OnceLock::new();
static WAITER_NEG_CACHE: std::sync::OnceLock<std::sync::Mutex<WaiterNegCache>> =
    std::sync::OnceLock::new();

fn waiter_hint_cache() -> &'static std::sync::Mutex<WaiterHintCache> {
    WAITER_HINT_CACHE.get_or_init(Default::default)
}

fn waiter_neg_cache() -> &'static std::sync::Mutex<WaiterNegCache> {
    WAITER_NEG_CACHE.get_or_init(Default::default)
}

/// Process-wide heap census readings for the waiter PID hint and short-TTL advisory negative-miss caches.
pub fn waiter_hint_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, shallow_hash, shallow_tree, Reading};
    let mut out = Vec::new();
    if let Some(cache) = WAITER_HINT_CACHE.get() {
        out.push(
            Reading::new(
                "seats.census.waiter_hints",
                "census.rs:WAITER_HINT_CACHE",
                "WAITER_HINT_CACHE_MAX",
            )
            .bound(WAITER_HINT_CACHE_MAX)
            .read(cache, |r, held| {
                let bytes: usize = shallow_hash(&held.entries)
                    + shallow_tree(&held.order)
                    + held
                        .entries
                        .iter()
                        .map(|((p, home, s), (_, h))| {
                            bytes_of(p) as usize
                                + home.as_ref().map_or(0, |home| bytes_of(home) as usize)
                                + s.capacity()
                                + h.mains
                                    .iter()
                                    .map(|(_, _, c)| 16 + c.capacity())
                                    .sum::<usize>()
                        })
                        .sum::<usize>();
                r.entries(held.entries.len()).bytes(bytes as u64)
            }),
        );
    }
    if let Some(cache) = WAITER_NEG_CACHE.get() {
        out.push(
            Reading::new(
                "seats.census.waiter_neg",
                "census.rs:WAITER_NEG_CACHE",
                "WAITER_HINT_CACHE_MAX",
            )
            .bound(WAITER_HINT_CACHE_MAX)
            .read(cache, |r, held| {
                let bytes: usize = shallow_hash(&held.entries)
                    + held
                        .entries
                        .keys()
                        .map(|(p, home, s)| bytes_of(p) as usize + home.as_ref().map_or(0, |home| bytes_of(home) as usize) + s.capacity())
                        .sum::<usize>();
                r.entries(held.entries.len()).bytes(bytes as u64)
            }),
        );
    }
    out
}

fn verify_waiter_hint(proc: &dyn ProcFs, global_dir: Option<&std::path::Path>, seat: &str, hint: &WaiterHint) -> bool {
    let Ok(Some(stat)) = proc.stat(hint.pid) else {
        return false;
    };
    if stat.starttime != hint.starttime
        || !WAITER_COMMS.contains(&stat.comm.as_str())
        || !matches!(proc.owned(hint.pid), Ok(true))
    {
        return false;
    }
    let Ok(Some(argv)) = read_cmdline(proc, hint.pid) else {
        return false;
    };
    let Some((named, follower)) = waiter_candidate(proc, hint.pid, &argv) else {
        return false;
    };
    if !named.eq_ignore_ascii_case(seat)
        || proc.stat(hint.pid).ok().flatten().map(|s| s.starttime) != Some(stat.starttime)
    {
        return false;
    }
    let mut mpids = Vec::with_capacity(hint.mains.len());
    for (mpid, mstart, mcomm) in &hint.mains {
        let Ok(Some(mstat)) = proc.stat(*mpid) else {
            return false;
        };
        if mstat.starttime != *mstart || mstat.comm != *mcomm {
            return false;
        }
        mpids.push(*mpid);
    }
    waiter_verdict(proc, hint.pid, &argv, waiter_sink(proc, hint.pid, follower, stat.session, &mpids), global_dir) == Sink::Wakes
}

fn store_waiter_hint(key: WaiterKey, hint: WaiterHint) {
    let Ok(mut guard) = waiter_hint_cache().lock() else {
        return;
    };
    if let Some((old_tick, _)) = guard.entries.remove(&key) {
        guard.order.remove(&old_tick);
    }
    while guard.entries.len() >= WAITER_HINT_CACHE_MAX {
        let Some((_, oldest)) = guard.order.pop_first() else {
            break;
        };
        guard.entries.remove(&oldest);
    }
    guard.tick = guard.tick.wrapping_add(1);
    let tick = guard.tick;
    guard.order.insert(tick, key.clone());
    guard.entries.insert(key, (tick, hint));
}

fn remove_waiter_hint(key: &WaiterKey) {
    let Ok(mut guard) = waiter_hint_cache().lock() else {
        return;
    };
    if let Some((old_tick, _)) = guard.entries.remove(key) {
        guard.order.remove(&old_tick);
    }
}

/// Fast-path check of the already-cached positive waiter PID hint for `seat`: live-verifies the single
/// cached PID (zero `/proc` directory listing, zero beacon registry scan) and evicts the hint if the
/// waiter has exited. Callers can short-circuit before scanning `.state/beacons/` when this returns `Some`.
pub fn seat_waiter_cached(
    proc: &dyn ProcFs,
    scope_root: &std::path::Path,
    global_dir: Option<&std::path::Path>,
    seat: &str,
) -> Option<(i32, u64)> {
    let key = (scope_root.to_path_buf(), own_fleet_home(global_dir).map(std::path::Path::to_path_buf), seat.to_ascii_lowercase());
    let cached = waiter_hint_cache()
        .lock()
        .ok()
        .and_then(|g| g.entries.get(&key).map(|(_, h)| h.clone()))?;
    if verify_waiter_hint(proc, global_dir, seat, &cached) {
        return Some((cached.pid, cached.starttime));
    }
    remove_waiter_hint(&key);
    None
}

/// Live-verified waiter lookup that:
/// 1. Checks the previously discovered positive PID hint (4 single-PID reads).
/// 2. Live-verifies any caller-supplied `candidate_pids` (e.g. from `.state/beacons/` registry)
///    before touching `/proc` directory listing.
/// 3. When `neg_ttl` is non-zero (advisory callers only; `Stop` gates MUST pass `Duration::ZERO`),
///    reuses a bounded short-TTL negative-miss memo instead of walking all of `/proc` on every hook
///    while a seat has no waiter.
///
/// `global_dir` and `options` are [`seat_waiter_with_lazy_options`]'s.
pub fn seat_waiter_with_hints<F>(
    proc: &dyn ProcFs,
    scope_root: &std::path::Path,
    global_dir: Option<&std::path::Path>,
    seat: &str,
    candidate_pids: &[(i32, u64)],
    neg_ttl: std::time::Duration,
    options: F,
) -> io::Result<Option<(i32, u64)>>
where
    F: FnOnce() -> WalkOptions,
{
    if let Some(hit) = seat_waiter_cached(proc, scope_root, global_dir, seat) {
        return Ok(Some(hit));
    }
    let key = (scope_root.to_path_buf(), own_fleet_home(global_dir).map(std::path::Path::to_path_buf), seat.to_ascii_lowercase());
    for &(pid, starttime) in candidate_pids {
        let hint = WaiterHint { pid, starttime, mains: Vec::new() };
        if verify_waiter_hint(proc, global_dir, seat, &hint) {
            store_waiter_hint(key.clone(), hint);
            if let Ok(mut neg) = waiter_neg_cache().lock() {
                neg.entries.remove(&key);
            }
            return Ok(Some((pid, starttime)));
        }
    }
    if !neg_ttl.is_zero() {
        let now = std::time::Instant::now();
        if let Ok(neg) = waiter_neg_cache().lock() {
            if let Some(&at) = neg.entries.get(&key) {
                if now.saturating_duration_since(at) < neg_ttl {
                    return Ok(None);
                }
            }
        }
    }
    let res = seat_waiter_inner(proc, seat, Some(key.clone()), global_dir, || std::borrow::Cow::Owned(options()))?;
    if !neg_ttl.is_zero() {
        if let Ok(mut neg) = waiter_neg_cache().lock() {
            if res.is_some() {
                neg.entries.remove(&key);
            } else {
                if neg.entries.len() >= WAITER_HINT_CACHE_MAX && !neg.entries.contains_key(&key) {
                    neg.entries.clear();
                }
                neg.entries.insert(key, std::time::Instant::now());
            }
        }
    } else if res.is_some() {
        if let Ok(mut neg) = waiter_neg_cache().lock() {
            neg.entries.remove(&key);
        }
    }
    Ok(res)
}

fn seat_waiter_inner<'a, F>(
    proc: &dyn ProcFs,
    seat: &str,
    cache_key: Option<WaiterKey>,
    global_dir: Option<&std::path::Path>,
    options: F,
) -> io::Result<Option<(i32, u64)>>
where
    F: FnOnce() -> std::borrow::Cow<'a, WalkOptions>,
{
    let mut on_tty: Vec<(i32, bool, i32, u64, Vec<String>)> = Vec::new();
    let mut unreadable_cmdline: Option<io::Error> = None;
    // A waiter whose proof would not answer is no "no waiter": it is the caller's UNKNOWN, never a verdict.
    let mut unknown: Option<String> = None;
    for name in proc.list()? {
        let Ok(pid) = name.parse::<i32>() else { continue };
        // Check ownership via stat("/proc/<pid>") (0 read bytes) BEFORE opening/reading `/proc/<pid>/stat`,
        // skipping kernel threads and other-user processes on every waiter scan.
        if !matches!(proc.owned(pid), Ok(true)) {
            continue;
        }
        let Ok(Some(stat)) = proc.stat(pid) else { continue };
        if !WAITER_COMMS.contains(&stat.comm.as_str()) {
            continue;
        }
        let argv = match read_cmdline(proc, pid) {
            Ok(Some(argv)) => argv,
            Ok(None) => continue,
            Err(err) => {
                if unreadable_cmdline.is_none() {
                    unreadable_cmdline = Some(err);
                }
                continue;
            }
        };
        let Some((named, follower)) = waiter_candidate(proc, pid, &argv) else { continue };
        if !named.eq_ignore_ascii_case(seat) || proc.stat(pid).ok().flatten().map(|s| s.starttime) != Some(stat.starttime) {
            continue;
        }
        if matches!(proc.fd_kind(pid, 1), Ok(FdKind::Char)) {
            on_tty.push((pid, follower, stat.session, stat.starttime, argv));
            continue;
        }
        let sink = waiter_verdict(proc, pid, &argv, waiter_sink(proc, pid, follower, stat.session, &[]), global_dir);
        if let Sink::Unknown(why) = &sink { unknown = unknown.or(Some(format!("waiter pid {pid}: {why}"))); }
        if sink == Sink::Wakes {
            if let Some(key) = cache_key {
                store_waiter_hint(key, WaiterHint { pid, starttime: stat.starttime, mains: Vec::new() });
            }
            return Ok(Some((pid, stat.starttime)));
        }
    }
    // Only a terminal waiter is judged against the seat's own processes, which a whole walk finds.
    let census = if on_tty.is_empty() { Census::default() } else { walk(proc, options().as_ref()) };
    let mains = census.by_seat.iter().find(|(k, _)| k.eq_ignore_ascii_case(seat)).map(|(_, v)| v.clone()).unwrap_or_default();
    for (pid, follower, session, start, argv) in on_tty {
        match waiter_verdict(proc, pid, &argv, waiter_sink(proc, pid, follower, session, &mains), global_dir) {
            Sink::Wakes => {
                if let Some(key) = cache_key {
                    let verified_mains: Vec<(i32, u64, String)> = census
                        .rows
                        .iter()
                        .filter(|r| mains.contains(&r.pid))
                        .map(|r| (r.pid, r.starttime, r.comm.clone()))
                        .collect();
                    if !verified_mains.is_empty() {
                        store_waiter_hint(key, WaiterHint { pid, starttime: start, mains: verified_mains });
                    }
                }
                return Ok(Some((pid, start)));
            }
            Sink::Unknown(why) => unknown = unknown.or(Some(format!("waiter pid {pid}: {why}"))),
            Sink::Deaf => {}
        }
    }
    match unknown {
        Some(why) => Err(io::Error::other(why)),
        None => match unreadable_cmdline {
            Some(err) => Err(io::Error::new(err.kind(), format!("waiter candidate cmdline would not read: {err}"))),
            None => Ok(None),
        },
    }
}

/// What a waiter's fd 1 reaches, as the wake-sink proof reads it: a reader, proven no reader, or a read that would not
/// answer. `Unknown` carries its reason and is neither of the others: a census never turns it into covered or DEAF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sink {
    /// The output reaches a reader: the waiter covers its seat.
    Wakes,
    /// Proven to reach no reader (DEAF).
    Deaf,
    /// A read the proof stands on would not answer; the reason is carried.
    Unknown(String),
}

pub fn waiter_wakes(proc: &dyn ProcFs, pid: i32, follower: bool, session: i32) -> bool {
    waiter_sink(proc, pid, follower, session, &[]) == Sink::Wakes
}

pub fn waiter_sink(proc: &dyn ProcFs, pid: i32, follower: bool, session: i32, seat_pids: &[i32]) -> Sink {
    let proven = |wakes: bool| if wakes { Sink::Wakes } else { Sink::Deaf };
    match proc.fd_kind(pid, 1) {
        Ok(FdKind::Fifo | FdKind::Socket) => Sink::Wakes,
        Ok(FdKind::Regular) if !follower => proven(session != 0 && (session == pid || proc.exists(session))),
        Ok(FdKind::Char) => {
            if session <= 0 || seat_pids.is_empty() {
                return Sink::Deaf;
            }
            match proc.link(pid, "fd/1") {
                Ok(target) if target.starts_with("/dev/pts/") => pty_session_owned_by_seat(proc, pid, session, seat_pids, &target),
                Ok(_) => Sink::Deaf,
                Err(err) if is_pid_gone(&err) => Sink::Deaf,
                Err(err) => Sink::Unknown(format!("/proc/{pid}/fd/1 would not read: {err}")),
            }
        }
        Err(err) if !is_pid_gone(&err) => Sink::Unknown(format!("/proc/{pid}/fd/1 would not read: {err}")),
        _ => Sink::Deaf,
    }
}

/// A link a proof reads, where a closed fd (`NotFound`) is a measured "none" and any other failure is UNKNOWN.
fn fd_link(proc: &dyn ProcFs, pid: i32, fd: &str) -> Result<Option<String>, String> {
    match proc.link(pid, fd) {
        Ok(target) => Ok(Some(target)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("/proc/{pid}/{fd} would not read: {err}")),
    }
}

/// Whether the waiter's session leader is, or descends from, one of the seat's processes, walked up through LIVE
/// pids only: an orphaned waiter keeps its dead seat's session id and a seat record outlives its process, so a hop
/// that no longer lives proves nothing (a dead seat read covered is a silent DEAF). The seat's OWN terminal (its
/// fd 0/1/2, the pane tty whose master the pane host holds) is never a wake sink: a line there reaches the screen,
/// not the model. A waiter that redirects stdout to another pty (different from its own controlling pty fd/0, or a
/// pty whose `/dev/ptmx` master the seat does not hold) also reads DEAF. An fd link or master listing that would not
/// read is UNKNOWN with its reason, never covered.
fn pty_session_owned_by_seat(proc: &dyn ProcFs, pid: i32, session: i32, seat_pids: &[i32], target: &str) -> Sink {
    match fd_link(proc, pid, "fd/0") {
        Err(why) => return Sink::Unknown(why),
        Ok(Some(fd0)) if fd0.starts_with("/dev/pts/") && fd0 != target => return Sink::Deaf,
        Ok(_) => {}
    }
    let mut cur = session;
    let mut seen = BTreeSet::new();
    for _ in 0..=ANCESTOR_HOPS {
        let Ok(Some(st)) = proc.stat(cur) else {
            return Sink::Deaf;
        };
        if seat_pids.contains(&cur) {
            for fd in ["fd/0", "fd/1", "fd/2"] {
                match fd_link(proc, cur, fd) {
                    Err(why) => return Sink::Unknown(why),
                    Ok(Some(t)) if t == target => return Sink::Deaf,
                    Ok(_) => {}
                }
            }
            return match proc.holds_pty_master(cur, target) {
                Ok(true) => Sink::Wakes,
                Ok(false) => Sink::Deaf,
                Err(err) => Sink::Unknown(format!("the seat's /dev/ptmx masters (pid {cur}) would not read: {err}")),
            };
        }
        if cur <= 1 || !seen.insert(cur) {
            return Sink::Deaf;
        }
        cur = st.ppid;
    }
    Sink::Deaf
}

pub(crate) fn descends(proc: &dyn ProcFs, pid: i32, ancestor: i32) -> bool {
    let mut cur = pid;
    for _ in 0..=ANCESTOR_HOPS {
        if cur <= 1 { return false; }
        let Ok(Some(stat)) = proc.stat(cur) else { return false };
        if cur == ancestor { return true; }
        cur = stat.ppid;
    }
    false
}

fn ancestry(rows: &mut [Row], stats: &BTreeMap<i32, (i32, u64)>, failed: &mut BTreeSet<i32>) {
    let pids: BTreeSet<i32> = rows.iter().map(|row| row.pid).collect();
    for row in rows.iter_mut() {
        let (mut parent, mut hops) = (row.ppid, 0);
        while parent > 1 && hops <= ANCESTOR_HOPS {
            if pids.contains(&parent) {
                row.child = true;
                row.parent_pid = Some(parent);
                break;
            }
            match stats.get(&parent) {
                Some(&(up, _)) => (parent, hops) = (up, hops + 1),
                None => break,
            }
        }
        if hops > ANCESTOR_HOPS { failed.insert(row.pid); }
    }
}

fn waiter_lineage(waiters: &[i32], stats: &BTreeMap<i32, (i32, u64)>, rows: &[Row]) -> BTreeMap<i32, WaiterLineage> {
    let by_pid: BTreeMap<i32, (bool, u64)> = rows.iter().map(|r| (r.pid, (r.child, r.starttime))).collect();
    let mut out = BTreeMap::new();
    for &pid in waiters {
        let Some(&(mut parent, mut born)) = stats.get(&pid) else { continue };
        let (starttime, mut hops) = (born, 0);
        loop {
            if parent <= 1 {
                out.insert(pid, WaiterLineage { starttime, main: None });
                break;
            }
            let Some(&(up_ppid, up_start)) = stats.get(&parent) else { break };
            if up_start > born { break; }
            if let Some(&(child, row_start)) = by_pid.get(&parent) {
                if !child {
                    if row_start == up_start { out.insert(pid, WaiterLineage { starttime, main: Some((parent, row_start)) }); }
                    break;
                }
            }
            hops += 1;
            if hops > ANCESTOR_HOPS { break; }
            (parent, born) = (up_ppid, up_start);
        }
    }
    out
}

fn nested(rows: &mut [Row]) {
    let at: BTreeMap<i32, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.pid, i))
        .collect();
    let mut inner: BTreeMap<i32, Vec<usize>> = BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(&up) = row.parent_pid.and_then(|pid| at.get(&pid)) else {
            continue;
        };
        let up = &rows[up];
        if row.child
            && !row.headless
            && up.cli == row.cli
            && (row.seat.is_none() || row.seat == up.seat)
        {
            inner.entry(up.pid).or_default().push(i);
        }
    }
    for i in 0..rows.len() {
        if rows[i].child || rows[i].headless {
            continue;
        }
        let Some(first) = inner.get(&rows[i].pid) else {
            continue;
        };
        let (mut leaves, mut walk) = (Vec::new(), first.clone());
        while let Some(below) = walk.pop() {
            match inner.get(&rows[below].pid) {
                Some(deeper) => walk.extend(deeper),
                None => leaves.push(below),
            }
        }
        let leaf = match leaves[..] {
            [leaf] if rows[leaf].home == rows[i].home => Some(leaf),
            _ => None,
        };
        let (session, via, pid) = match leaf {
            Some(leaf) => (
                rows[leaf].session.clone(),
                rows[leaf].session_via,
                Some(rows[leaf].pid),
            ),
            None => (None, None, None),
        };
        (rows[i].session, rows[i].session_via, rows[i].harness_pid) = (session, via, pid);
    }
}

fn shared(rows: &mut [Row]) {
    let mut groups: BTreeMap<(&'static str, String), Vec<usize>> = BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        if let (false, Some(session)) = (row.child, &row.session) {
            groups
                .entry((row.cli, session.clone()))
                .or_default()
                .push(i);
        }
    }
    for group in groups.values().filter(|group| group.len() > 1) {
        let owner = *group
            .iter()
            .min_by_key(|&&i| (rows[i].starttime, rows[i].pid))
            .expect("non-empty");
        for &i in group {
            rows[i].session_shared = true;
            if i != owner {
                (rows[i].session, rows[i].session_via) = (None, None);
            }
        }
    }
}

pub fn hook_session(state_dir: &std::path::Path, pid: i32, starttime: u64) -> Option<String> {
    let config = crate::sessions::SessionConfig::default();
    match crate::sessions::hook_session(state_dir, u32::try_from(pid).ok()?, &starttime.to_string(), &config) {
        crate::sessions::SessionLookup::Found(info) => Some(info.session_id),
        _ => None,
    }
}

/// The real `/proc` reader. Every method maps a failed read to `Err`, so the walk marks its source
/// unreadable rather than folding a failure into an absence.
#[derive(Debug, Clone)]
pub struct RealProc {
    pub root: std::path::PathBuf,
}

pub fn started_at(proc_root: &std::path::Path, starttime: u64) -> Option<f64> {
    #[cfg(target_os = "macos")]
    if proc_root == std::path::Path::new("/proc") {
        return Some(starttime as f64 / 1_000_000.0);
    }
    let stat = std::fs::read(proc_root.join("stat")).ok()?;
    let btime: f64 = String::from_utf8_lossy(&stat).lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))?;
    let ticks = fleetd_infra::proc::clock_ticks()? as f64;
    Some(btime + starttime as f64 / ticks)
}

impl Default for RealProc {
    fn default() -> Self {
        Self {
            root: std::path::PathBuf::from("/proc"),
        }
    }
}

/// The most one `/proc/<pid>/<name>` read takes. The kernel caps argv plus environ at 6 MiB (3/4 of _STK_LIM), so a
/// longer read is no proc file and errs, never a silent prefix.
const PROC_READ_MAX_BYTES: u64 = 8 << 20;

impl RealProc {
    fn path(&self, pid: i32, name: &str) -> std::path::PathBuf {
        self.root.join(pid.to_string()).join(name)
    }

    /// One proc file's bytes through fleetd-infra's bounded no-follow read: a link, FIFO or directory in its place
    /// is an error, never a read of something else.
    fn read(&self, pid: i32, name: &str) -> io::Result<Vec<u8>> {
        fleetd_infra::fs::read_no_follow(&self.path(pid, name), PROC_READ_MAX_BYTES, false).map(|(bytes, _)| bytes)
    }

    #[cfg(target_os = "macos")]
    fn is_live_darwin(&self) -> bool {
        self.root == std::path::Path::new("/proc")
    }
}

impl ProcFs for RealProc {
    fn root_hint(&self) -> Option<&std::path::Path> {
        Some(&self.root)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let pids = fleetd_infra::proc::macos_list_pids_for_uid(fleetd_infra::peer::effective_uid())?;
            return Ok(pids.into_iter().map(|pid| pid.to_string()).collect());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn stat(&self, pid: i32) -> io::Result<Option<Stat>> {
        Ok(self.stat_exec(pid)?.map(|(stat, _)| stat))
    }

    fn stat_exec(&self, pid: i32) -> io::Result<Option<(Stat, u64)>> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let Ok(pid_u32) = u32::try_from(pid) else {
                return Ok(None);
            };
            return match fleetd_infra::proc::macos_bsdinfo(pid_u32)? {
                Some(info) => Ok(Some((Stat {
                    comm: info.comm,
                    ppid: info.ppid as i32,
                    starttime: info.starttime,
                    session: info.sid,
                }, 0))),
                None => Ok(None),
            };
        }
        let raw = match self.read(pid, "stat") {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => return Ok(None),
            Err(err) => return Err(err),
        };
        read_stat(&raw)
            .map(|stat| stat.map(|stat| (stat, env_start(&raw))))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat would not parse"))
    }

    fn link(&self, pid: i32, name: &str) -> io::Result<String> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let pid_u32 = u32::try_from(pid)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
            return match name {
                "exe" => fleetd_infra::proc::macos_pidpath(pid_u32),
                "cwd" => fleetd_infra::proc::macos_cwd(pid_u32),
                "ns/pid" => Err(io::Error::new(io::ErrorKind::NotFound, "macOS has no PID namespaces")),
                other => {
                    if let Some(fd_str) = other.strip_prefix("fd/") {
                        let fd = fd_str
                            .parse::<i32>()
                            .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "invalid fd"))?;
                        fleetd_infra::proc::macos_fd_link(pid_u32, fd)
                    } else {
                        Err(io::Error::new(io::ErrorKind::NotFound, format!("unsupported proc link on macOS: {other}")))
                    }
                }
            };
        }
        Ok(std::fs::read_link(self.path(pid, name))?
            .to_string_lossy()
            .into_owned())
    }

    fn file(&self, pid: i32, name: &str) -> io::Result<Vec<u8>> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let pid_u32 = u32::try_from(pid)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
            return match name {
                "cmdline" => fleetd_infra::proc::macos_procargs2(pid_u32).map(|args| args.cmdline_bytes()),
                "environ" => fleetd_infra::proc::macos_procargs2(pid_u32).map(|args| args.environ_bytes()),
                "comm" => match fleetd_infra::proc::macos_bsdinfo(pid_u32)? {
                    Some(info) => Ok(format!("{}\n", info.comm).into_bytes()),
                    None => Err(io::Error::new(io::ErrorKind::NotFound, "process not found")),
                },
                "status" => match fleetd_infra::proc::macos_bsdinfo(pid_u32)? {
                    Some(info) => Ok(fleetd_infra::proc::format_synthetic_status(&info.comm, info.ppid, info.uid).into_bytes()),
                    None => Err(io::Error::new(io::ErrorKind::NotFound, "process not found")),
                },
                "stat" => match fleetd_infra::proc::macos_bsdinfo(pid_u32)? {
                    Some(info) => Ok(fleetd_infra::proc::format_synthetic_stat(
                        info.pid,
                        &info.comm,
                        info.ppid,
                        info.pgid,
                        info.sid,
                        info.starttime,
                    ).into_bytes()),
                    None => Err(io::Error::new(io::ErrorKind::NotFound, "process not found")),
                },
                other => Err(io::Error::new(io::ErrorKind::NotFound, format!("unsupported proc file on macOS: {other}"))),
            };
        }
        self.read(pid, name)
    }

    fn fd_kind(&self, pid: i32, fd: u32) -> io::Result<FdKind> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let pid_u32 = u32::try_from(pid)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
            return fleetd_infra::proc::macos_fd_kind(pid_u32, fd).map(|kind| match kind {
                fleetd_infra::proc::MacOsFdKind::Fifo => FdKind::Fifo,
                fleetd_infra::proc::MacOsFdKind::Socket => FdKind::Socket,
                fleetd_infra::proc::MacOsFdKind::Regular => FdKind::Regular,
                fleetd_infra::proc::MacOsFdKind::Char => FdKind::Char,
                fleetd_infra::proc::MacOsFdKind::Other => FdKind::Other,
            });
        }
        use std::os::unix::fs::FileTypeExt;
        let file_type = std::fs::metadata(self.path(pid, &format!("fd/{fd}")))?.file_type();
        Ok(if file_type.is_fifo() {
            FdKind::Fifo
        } else if file_type.is_socket() {
            FdKind::Socket
        } else if file_type.is_char_device() {
            FdKind::Char
        } else if file_type.is_file() {
            FdKind::Regular
        } else {
            FdKind::Other
        })
    }

    fn exists(&self, pid: i32) -> bool {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            return u32::try_from(pid).is_ok_and(fleetd_infra::proc::macos_pid_exists);
        }
        self.root.join(pid.to_string()).exists()
    }

    fn owned(&self, pid: i32) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let pid_u32 = u32::try_from(pid)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
            return match fleetd_infra::proc::macos_bsdinfo(pid_u32) {
                Ok(Some(info)) => Ok(info.uid == fleetd_infra::peer::effective_uid()),
                Ok(None) => Err(io::Error::new(io::ErrorKind::NotFound, "process not found")),
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Ok(false),
                Err(err) => Err(err),
            };
        }
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(self.root.join(pid.to_string()))?.uid();
        Ok(uid == fleetd_infra::peer::effective_uid())
    }

    fn holds_pty_master(&self, pid: i32, pts: &str) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        if self.is_live_darwin() {
            let _ = (pid, pts);
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        let Some(idx) = pts.strip_prefix("/dev/pts/").filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit())) else {
            return Ok(false);
        };
        // A fd that closed between the listing and its read is gone (NotFound), a measured "not this one"; any other
        // failure is remembered, and answers Err unless a held master is found anyway.
        let mut unread = None;
        for entry in std::fs::read_dir(self.path(pid, "fd"))? {
            let entry = entry?;
            match std::fs::read_link(entry.path()) {
                Ok(link) if link.as_os_str() == "/dev/ptmx" => {}
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    unread = Some(err);
                    continue;
                }
            }
            match self.file(pid, &format!("fdinfo/{}", entry.file_name().to_string_lossy())) {
                Ok(raw) if String::from_utf8_lossy(&raw).lines().any(|l| l.strip_prefix("tty-index:").is_some_and(|v| v.trim() == idx)) => {
                    return Ok(true);
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => unread = Some(err),
            }
        }
        unread.map_or(Ok(false), Err)
    }
}

/// `env_start`'s index among the fields after the comm in `/proc/<pid>/stat` (proc(5) field 50; the first is field 3).
const STAT_ENV_START: usize = 50 - 3;

/// `/proc/<pid>/stat`'s `env_start`, 0 when absent or hidden.
fn env_start(raw: &[u8]) -> u64 {
    raw.iter()
        .rposition(|byte| *byte == b')')
        .and_then(|right| std::str::from_utf8(&raw[right + 1..]).ok())
        .and_then(|rest| rest.split_ascii_whitespace().nth(STAT_ENV_START)?.parse().ok())
        .unwrap_or(0)
}

pub fn read_stat(raw: &[u8]) -> Option<Option<Stat>> {
    let left = raw.iter().position(|byte| *byte == b'(')?;
    let right = raw.iter().rposition(|byte| *byte == b')')?;
    let comm = String::from_utf8_lossy(raw.get(left + 1..right)?).into_owned();
    let rest: Vec<&[u8]> = raw
        .get(right + 2..)?
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .collect();
    if rest.first() == Some(&&b"Z"[..]) {
        return Some(None);
    }
    let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse::<i64>().ok();
    Some(Some(Stat {
        comm,
        ppid: number(rest.get(1)?)? as i32,
        session: number(rest.get(3)?)? as i32,
        starttime: number(rest.get(19)?)? as u64,
    }))
}


pub fn holder_liveness(census: &Census, holder: &str, session: Option<&str>, verdict: &mut dyn FnMut(&str) -> Result<Option<crate::state::Facts>, String>) -> Result<&'static str, String> {
    let session = session.filter(|s| !s.is_empty());
    let is_main = |row: &Row| !row.child && !row.headless;
    if let Some(sid) = session {
        if census.rows.iter().any(|row| is_main(row) && row.session.as_deref() == Some(sid)) { return Ok("live"); }
    }
    if !holder.is_empty() {
        if let Some(facts) = verdict(holder)? {
            if matches!(&facts.program, crate::Fact::Word(w) if w == crate::state::RUNNING) { return Ok("live"); }
            if matches!(&facts.program, crate::Fact::Word(w) if w == crate::state::NOT_RUNNING) || facts.retired == crate::Fact::Bool(true) || facts.park.truthy() { return Ok("stale"); }
            return Ok("unknown");
        }
    }
    if session.is_some() {
        if census.complete() {
            let unattributed = census.rows.iter().any(|row| is_main(row) && row.seat.as_deref().is_none_or(str::is_empty));
            return Ok(if unattributed { "unknown" } else { "stale" });
        }
        return Ok("unknown");
    }
    Ok("unknown")
}

pub fn liveness_mark(liveness: &str, resource: &str) -> String {
    match liveness {
        "stale" => format!("  STALE \u{2014} holder is dead; `fab work release {resource} --stale`"),
        "unknown" => "  UNKNOWN \u{2014} liveness unprovable; NOT releasable".to_owned(),
        _ => String::new(),
    }
}

/// Evaluate liveness for `(resource, holder, session)` claims over ONE census, reading each holder's
/// verdict at most once per board; any unreadable verdict defers the board.
pub fn holder_liveness_board(census: &Census, claims: &[(String, String, Option<String>)], mut verdict: impl FnMut(&str) -> Result<Option<crate::state::Facts>, String>) -> Result<Vec<(String, &'static str, String)>, String> {
    let mut cache: BTreeMap<String, Option<crate::state::Facts>> = BTreeMap::new();
    let mut cached = |holder: &str| -> Result<Option<crate::state::Facts>, String> {
        if let Some(hit) = cache.get(holder) { return Ok(hit.clone()); }
        let got = verdict(holder)?;
        cache.insert(holder.to_owned(), got.clone());
        Ok(got)
    };
    let mut out = Vec::with_capacity(claims.len());
    for (resource, holder, session) in claims {
        let word = holder_liveness(census, holder, session.as_deref(), &mut cached)?;
        out.push((resource.clone(), word, format!("  {resource} -> {holder}{}", liveness_mark(word, resource))));
    }
    Ok(out)
}

#[cfg(test)]
mod subagent_transcript_tests {
    use super::*;

    #[test]
    fn claude_sessions_never_binds_a_subagent_transcript() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-seats-98ddbbe44d-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = "/work/demo-worktree";
        let proj = std::path::PathBuf::from(claude_project(&root.to_string_lossy(), cwd));
        std::fs::create_dir_all(&proj).unwrap();

        let real_id = "5f8c2614-d7aa-4c1e-9b0e-0123456789ab";
        let real_file = proj.join(format!("{real_id}.jsonl"));
        std::fs::write(&real_file, b"{}\n").unwrap();
        let base_t = std::fs::metadata(&real_file).unwrap().modified().unwrap();

        // Both a short subagent transcript and a 42-byte `agent-*` transcript newer than the real one.
        let sub_short = proj.join("agent-a2f4c1.jsonl");
        std::fs::write(&sub_short, b"{}\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&sub_short)
            .unwrap()
            .set_modified(base_t + std::time::Duration::from_secs(5))
            .unwrap();
        let sub_42 = proj.join("agent-00000000-0000-0000-0000-000000.jsonl");
        assert_eq!(sub_42.file_name().unwrap().len(), 42);
        std::fs::write(&sub_42, b"{}\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&sub_42)
            .unwrap()
            .set_modified(base_t + std::time::Duration::from_secs(10))
            .unwrap();

        let found = claude_sessions(&root.to_string_lossy(), cwd);
        assert_eq!(found, vec![real_id.to_owned()], "must skip subagent transcripts: {found:?}");

        std::fs::remove_file(&real_file).unwrap();
        let only_sub = claude_sessions(&root.to_string_lossy(), cwd);
        assert!(only_sub.is_empty(), "subagent-only dir must yield no session: {only_sub:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_sessions_lists_packed_zst_transcripts_without_duplicating_14274() {
        let root = std::env::temp_dir().join(format!("g5-census-zst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = "/tmp/demo-zst";
        let proj = std::path::PathBuf::from(claude_project(&root.to_string_lossy(), cwd));
        std::fs::create_dir_all(&proj).unwrap();
        let packed_id = "11111111-2222-3333-4444-555555555555";
        let both_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        std::fs::write(proj.join(format!("{packed_id}.jsonl.zst")), b"zst").unwrap();
        std::fs::write(proj.join(format!("{both_id}.jsonl")), b"{}\n").unwrap();
        std::fs::write(proj.join(format!("{both_id}.jsonl.zst")), b"zst").unwrap();
        std::fs::write(proj.join("agent-00000000-0000-0000-0000-000000.jsonl.zst"), b"zst").unwrap();
        let found = claude_sessions(&root.to_string_lossy(), cwd);
        assert_eq!(found.len(), 2, "must include packed session and deduplicate plain+packed twin: {found:?}");
        assert!(found.contains(&packed_id.to_owned()), "missing packed session: {found:?}");
        assert!(found.contains(&both_id.to_owned()), "missing deduplicated session: {found:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
