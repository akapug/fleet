//! `foldresume` — a placed fold's pane delivery and its way back (gen3 `fleetd/seats/foldresume.py`, read at gen3 main
//! b511d98c4f). Placing a fold is not a confirmed switch: this module binds the live seat, types its one line under
//! custody, observes the switch, and keeps the receipt that undoes it.
//!
//! # What this module ports, with citations
//!
//! * the bound target and its transcript proofs: [`Target`] (foldresume.py:17-29), [`transcript_stat`] and
//!   [`transcript_stamp`] over statkey's racy-clean rule (:32-45; fleetd/statkey.py `identity`/`settled`), the store
//!   binding [`project_store`], [`session_transcript`] with its alias proofs, [`project_transcript`] (:48-148);
//! * the resume line, Claude's or a family adapter's ([`resume_line`], :160-167; foldport.py `resume_line`);
//! * the one window rule for supplied folds and rollback, [`context_window`] (:186-249; harnesses.py
//!   `fold_port`/`model_window`);
//! * the live pane proof [`live_target`] and its switch observation [`observed_resume`] (:252-339);
//! * the delivery: the conditional send or the read-then-send typer (`_submit_line`, :342-379; recut.py:28-122
//!   `read_input`/`type_into_empty`), the notice-and-stash box for the continue line (`_boxed_line`, :382-420), the
//!   post-fold continue line [`continue_pane`] (:600-676);
//! * the way back's readers: [`read_transition`], [`way_back`] (:755-795), and the fold sensor's receipt read
//!   [`fold_receipt`] (fleetd/bones/seathealthread.py:1020-1037);
//! * the observed context the window rule reads, [`context_tokens`] over the last [`OBSERVED_TAIL`] bytes
//!   (fleetd/hooks/compaction.py:2266-2307 `context_reading`/`context_tokens`), and the original's Code Mode marker
//!   [`transcript_mode`] (sessionfold.py:4328-4351);
//! * [`request`], the one slash command typed under re-proved admission, source bytes and pane (:797-886).
//!
//! # What it does not port, named
//!
//! Every remaining piece of foldresume.py has one caller, `fleetd/seats/autofold.py`, which gen5 drops by the owner's
//! ruling (ledger divergence `drop-autofold`, owner 12-03 8:30am PT): `construction_target` and `interrupt_target`
//! (the busy build and the Escape interrupt), `cwd_reaches`, `_request_port` and `observed_port_resume` (a vendor
//! seat's typed resume), `_first_turn_stamp`/`first_turn`, and `request`'s `boxed`/`notice`/`reserve` arms. The
//! draft-stash delivery (`draft_arm`, `_draft_delivery`, `_recovery_copy`) is unreachable in gen3 itself: no adapter
//! claims `send_fold_stash` (orca.py:786-795, tmux.py:307-316), so [`request`] keeps only its submit path.
//!
//! The way back's writers, `record_way_back` and `record_way_back_port` (foldresume.py:728-752), belong to placement:
//! gen3 calls them only after a fold is placed (fold.py:724, 787, 812; foldbreakglass.py:125), and gen5 places no fold
//! yet (`fleet seat fold` answers `--dry-run` only). `fleet seat fold undo` reads the receipts gen3's placements wrote,
//! in all three shapes on disk. Their byte-exact port is lane commit 8aae56c74, for the placement lane to restore.
//!
//! # Who calls it
//!
//! `fleet seat fold undo <seat>` (duty.rs `seat_fold_undo`, gen3 fold.py:827-855 `_undo`) binds the live target, reads
//! the way back and requests the original through [`request`]; duty.rs `FoldVerbs` is the production [`Verbs`].
//!
//! # Seams
//!
//! [`Verbs`] is what gen3's `verbs` hands this module: the seat register, the process census, the hook turn read,
//! the pane hosts, the hold gate and the settings. Each read is owned by the module that owns that state; this module
//! owns every decision made over them.

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::census::{self, Census, Row};
use crate::health::FoldReceipt;
use crate::host::{self, BoxClock, Draft, DraftState, Hold, Holds, HostError, PaneHost, Settings};
use crate::lifecycle::{self, ProcessRow};
use crate::recipe::{self, FoldPort};
use crate::{record, Error, SeatRecord};

/// How much of a transcript's tail the observed-context read takes (foldresume.py:171 `OBSERVED_TAIL`).
pub const OBSERVED_TAIL: u64 = 1 << 20;
/// How much of a session's tail its resume size is read from (sessionfold.py:670 `resumable`'s `tail_bytes`).
pub const RESUME_TAIL: u64 = 64 << 20;
/// The one line queued into a pane right after a placed fold moves a seat onto it, so the seat re-arms its beacon and
/// resumes open work instead of sitting idle at the prompt (foldresume.py:579, 12-02: codex's fold sat idle until a
/// human typed).
pub const CONTINUE_LINE: &str = "continue: re-arm your beacon (fleet chat wait), then resume your open work";
/// The folder under `<global>/.state` that holds each placed fold's way back (foldresume.py:728).
pub const TRANSITIONS: &str = "fold-transitions";
/// The turn words [`Verbs::hook_turn`] answers (gen3 `state.hook_turn`).
pub const IDLE: &str = "IDLE";
pub const ERRORED: &str = "ERRORED";
/// The settings this module reads, each with its gen3 named default in `fleetd/defaults.d`.
pub const PANE_HOST_KEY: &str = "seats.pane_host";
pub const AUTO_COMPACT_WINDOW_KEY: &str = "seatconfig.auto_compact_window";
pub const MODEL_WINDOWS_KEY: &str = "seat.model_windows";
pub const PROMPT_KEY: &str = "seats.presence_prompt_s";
pub const SETTLE_KEY: &str = "seats.presence_settle_s";
pub const GRACE_KEY: &str = "seats.box_grace_s";
pub const CAP_KEY: &str = "seats.box_cap_s";
/// The why the box carries for a line no caller named (presence.py:136 `why="a fleet line"`).
const BOX_WHY: &str = "a fleet line";
/// The why the continue line's box carries (foldresume.py:615).
const CONTINUE_WHY: &str = "this seat's post-fold continue line";
/// What the box names a fold's own line for (foldresume.py:382 `_boxed_line`'s default `why`).
const RESUME_WHY: &str = "this seat's fold (/resume)";

/// live_target's refusal when the pane's turn does not read IDLE (foldresume.py:173 `NOT_IDLE`).
pub fn not_idle(turn: Option<&str>) -> String {
    format!("the target pane is not known idle ({})", turn.unwrap_or("UNKNOWN"))
}

/// What gen3's `verbs` gives this module. Each read belongs to the module that owns the state it reads.
pub trait Verbs {
    /// The settings engine (duty 11): the keys above.
    fn settings(&self) -> &dyn Settings;
    /// `<fleet global>`, under which `.state/fold-transitions` and `.state/reflex-state` live.
    fn global_dir(&self) -> PathBuf;
    /// The chat dir, under which the seat custody fence lives (seatfence.py:37).
    fn chat_dir(&self) -> PathBuf;
    /// The seat's record (register.get); `Ok(None)` for no record, `Err` for one that did not read.
    fn record(&self, seat: &str) -> Result<Option<Map<String, Value>>, Error>;
    /// The process census for this seat (procs.for_seat); `fresh` asks for a new walk, not a held one.
    fn census(&self, seat: &str, record: &Map<String, Value>, fresh: bool) -> Result<Census, Error>;
    /// The turn word the seat's own hook record answers for `session` (gen3 `state.hook_turn`): IDLE, BUSY, ERRORED,
    /// or `None` when it cannot say.
    fn hook_turn(&self, session: &str, config_home: &str) -> Option<String>;
    /// The pane host a name builds (hosts.named).
    fn host(&self, name: &str) -> Result<Box<dyn PaneHost + '_>, HostError>;
    /// The hold reader the gate asks (holdtell.held); `None` gates nothing.
    fn holds(&self) -> Option<&dyn Holds>;
    /// Tell the seat's lead once per hold episode that a typer was held (holdtell.tell).
    fn tell_held(&self, seat: &str, why: &str, episode: &str);
    /// The context window the live process resolved (the autocompact gauge's `window`), or `None`.
    fn process_window(&self, row: &Row, config_home: Option<&str>) -> Option<i64>;
    /// The context the harness reads for `session` now (fleetd/hooks/compaction.py `context_tokens` over the session's
    /// newest transcript, its last [`OBSERVED_TAIL`] bytes), or `None` when it does not read.
    fn observed_context(&self, record: &Map<String, Value>, session: &str) -> Option<i64>;
    /// The epoch of the newest proven owner prompt in `transcript` (presence.owner_prompted_at), or `None`.
    fn owner_prompt_at(&self, transcript: &str) -> Option<f64>;
    /// A ported family's live target, proved by its adapter (foldport.live_target_record).
    fn port_target(
        &self,
        seat: &str,
        record: &Map<String, Value>,
        port: &FoldPort,
        recovery: bool,
        destination: Option<&str>,
    ) -> Result<Target, Error>;
    /// Wall-clock seconds.
    fn now(&self) -> f64;
    /// Sleep this many seconds (the box's waits).
    fn sleep(&self, seconds: f64);
}

/// A bound seat: its pane, its process, its config home and project, and the session it holds
/// (foldresume.py:17-29). A build-only target carries zeros and empty strings where it proved no pane.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Target {
    pub host: String,
    pub pane: String,
    pub pid: i64,
    pub birth: i64,
    pub leader: i64,
    pub home: String,
    pub project: String,
    pub session: String,
    pub source: String,
    /// The family's fold port for a cv-ported family; `None` is the Claude path.
    pub port: Option<FoldPort>,
}

/// The bare words of an error: gen3 raises ValueError(words), so a caller compares and prints the words alone.
pub fn words(err: &Error) -> String {
    match err {
        Error::Refused(why) | Error::Unreadable(why) | Error::NotFound(why) => why.clone(),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Paths, spelled as gen3's os.path spells them
// ---------------------------------------------------------------------------------------------------------------------

fn join(base: &str, name: &str) -> String {
    Path::new(base).join(name).to_string_lossy().into_owned()
}

/// `os.path.basename`.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `os.path.dirname`.
fn dirname(path: &str) -> String {
    let head = match path.rfind('/') {
        Some(at) => &path[..=at],
        None => "",
    };
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/').to_owned()
    } else {
        head.to_owned()
    }
}

/// `os.path.realpath` (non-strict): every link on the way resolved, a missing tail kept as spelled.
fn realpath(path: &str) -> String {
    let start = if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    let mut pending: Vec<std::ffi::OsString> =
        start.components().rev().map(|c| c.as_os_str().to_os_string()).collect();
    let mut out = PathBuf::from("/");
    // gen3 `os.path.realpath` stops resolving a link cycle and keeps the rest as spelled; 40 hops is Linux's own
    // MAXSYMLINKS (a kernel constant, not a fleet policy).
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        if part == "/" || part == "." || part.is_empty() {
            continue;
        }
        if part == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&part);
        let link = std::fs::symlink_metadata(&next).map(|md| md.file_type().is_symlink()).unwrap_or(false);
        if link && hops < 40 {
            if let Ok(text) = std::fs::read_link(&next) {
                hops += 1;
                if text.is_absolute() {
                    out = PathBuf::from("/");
                }
                pending.extend(text.components().rev().map(|c| c.as_os_str().to_os_string()));
                continue;
            }
        }
        out = next;
    }
    out.to_string_lossy().into_owned()
}

fn is_link(path: &str) -> bool {
    std::fs::symlink_metadata(path).map(|md| md.file_type().is_symlink()).unwrap_or(false)
}

fn lexists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_file(path: &str) -> bool {
    std::fs::metadata(path).map(|md| md.is_file()).unwrap_or(false)
}

fn is_dir(path: &str) -> bool {
    std::fs::metadata(path).map(|md| md.is_dir()).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------------------------------
// The transcript stamp (foldresume.py:32-45, fleetd/statkey.py)
// ---------------------------------------------------------------------------------------------------------------------

/// statkey's key: `(dev, inode, size, mtime_ns, ctime_ns)`, believed only once [`settled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

impl Stamp {
    /// statkey.identity over a stat.
    pub fn of(md: &std::fs::Metadata) -> Self {
        Stamp {
            dev: md.dev(),
            ino: md.ino(),
            size: md.size(),
            mtime_ns: md.mtime().saturating_mul(1_000_000_000).saturating_add(md.mtime_nsec()),
            ctime_ns: md.ctime().saturating_mul(1_000_000_000).saturating_add(md.ctime_nsec()),
        }
    }

    /// statkey.settled: a stat taken at `when_ns` is older than the racy window, so no later write can reuse its stamps.
    pub fn settled(&self, when_ns: i64, window_ns: i64) -> bool {
        when_ns.saturating_sub(self.mtime_ns.max(self.ctime_ns)) > window_ns
    }
}

fn now_ns() -> i64 {
    fleetd_infra::time::unix_now_ns()
        .map_or(0, |ns| ns.clamp(0, i128::from(i64::MAX)) as i64)
}

/// The transcript's own stat, never a link's target (foldresume.py:32-36).
pub fn transcript_stat(path: &str) -> Result<std::fs::Metadata, Error> {
    let md = std::fs::symlink_metadata(path).map_err(|e| Error::unreadable(format!("{path}: {e}")))?;
    if !md.file_type().is_file() {
        return Err(Error::refused("the transcript is not a regular file"));
    }
    Ok(md)
}

/// The transcript's stamp (foldresume.py:39-45). With `settle` (the racy window in ns) the stamp must already be
/// settled: a later stat cannot make a racy baseline safe.
pub fn transcript_stamp(path: &str, settle: Option<i64>) -> Result<Stamp, Error> {
    let observed = now_ns();
    let stamp = Stamp::of(&transcript_stat(path)?);
    if let Some(window) = settle {
        if !stamp.settled(observed, window) {
            return Err(Error::refused(
                "the source transcript is too recently changed to prove stable; retry when it settles",
            ));
        }
    }
    Ok(stamp)
}

// ---------------------------------------------------------------------------------------------------------------------
// The store binding (foldresume.py:48-148, transcripts.py)
// ---------------------------------------------------------------------------------------------------------------------

/// The real folder a Claude config home keeps its transcripts in (foldresume.py:48-53). On a shared login home
/// `projects` is itself a link, so the store is where that link lands.
pub fn project_store(home: &str) -> String {
    realpath(&join(home, "projects"))
}

/// Every copy of one session's transcript under a config home, `projects/<project>/<session>.jsonl`, links included
/// (transcripts.py `transcript_paths`: a glob, whose `*` skips dot folders).
fn transcript_paths(home: &str, session: &str) -> Vec<String> {
    let projects = join(home, "projects");
    let Ok(entries) = std::fs::read_dir(&projects) else { return Vec::new() };
    let name = format!("{session}.jsonl");
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let folder = entry.file_name().to_string_lossy().into_owned();
        if folder.starts_with('.') {
            continue;
        }
        let candidate = join(&join(&projects, &folder), &name);
        if lexists(Path::new(&candidate)) {
            out.push(candidate);
        }
    }
    out
}

/// The newest regular transcript among a session's copies; a link is not one (transcripts.py `newest_readable`).
fn newest_readable(paths: &[String]) -> Option<String> {
    let mut newest: Option<(f64, &String)> = None;
    for path in paths {
        let Ok(md) = std::fs::symlink_metadata(path) else { continue };
        let at = md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9;
        if md.file_type().is_file() && newest.is_none_or(|(best, _)| at > best) {
            newest = Some((at, path));
        }
    }
    newest.map(|(_, path)| path.clone())
}

fn valid_session_segment(session: &str) -> bool {
    !session.is_empty()
        && !session.contains('/')
        && !session.contains('\\')
        && !session.contains('\0')
        && !matches!(session, "." | "..")
}

/// The placed session's transcript in the bound project, canonical and regular (foldresume.py:142-148).
pub fn project_transcript(project: &str, home: &str, session: &str) -> Result<String, Error> {
    if !valid_session_segment(session) {
        return Err(Error::refused(format!("session {session} does not bind a transcript in this project's store")));
    }
    let path = join(project, &format!("{session}.jsonl"));
    let store = project_store(home);
    let in_store = Path::new(&path).starts_with(Path::new(&store)) && path != store;
    if !in_store || realpath(&path) != path || !is_file(&path) {
        return Err(Error::refused(format!("session {session} does not bind a transcript in this project's store")));
    }
    Ok(path)
}

/// Find the transcript by session, not cwd: a worktree's regular copy may be in the main checkout's project
/// (foldresume.py:56-82). Only a proved idle fold source supplies `cwd`; it must name the unique regular copy when
/// links exist. With `unique_regular`, one regular copy whose every link is a direct link to it binds with no cwd.
pub fn session_transcript(
    home: &str,
    session: &str,
    cwd: Option<&str>,
    unique_regular: bool,
) -> Result<(String, String), Error> {
    let copies = if home.is_empty() || session.is_empty() { Vec::new() } else { transcript_paths(home, session) };
    let aliases: BTreeSet<&String> = copies.iter().filter(|path| is_link(path)).collect();
    let found = if aliases.is_empty() { newest_readable(&copies) } else { None };
    let regulars: Vec<&String> = copies.iter().filter(|path| !aliases.contains(path)).collect();
    let cwd = cwd.filter(|cwd| !cwd.is_empty());
    if !aliases.is_empty() && cwd.is_none() && unique_regular && regulars.len() == 1 {
        if let Some(bound) = alias_proof_branch(home, session, &aliases, regulars[0])? {
            return Ok(bound);
        }
    }
    if let (false, Some(cwd)) = (aliases.is_empty(), cwd) {
        let current = join(&census::claude_project(home, cwd), &format!("{session}.jsonl"));
        if regulars.len() == 1 && *regulars[0] == current {
            if let Some(bound) = alias_proof_branch(home, session, &aliases, &current)? {
                return Ok(bound);
            }
        }
    }
    let Some(found) = found else {
        return Err(Error::refused(format!("session {session} does not bind a transcript in this project's store")));
    };
    let project = join(&project_store(home), basename(&dirname(&found)));
    let source = project_transcript(&project, home, session)?;
    Ok((project, source))
}

/// Prove one regular copy against every link: `Some((project, canonical))` when each link is a direct link to the
/// canonical regular copy, else `None` (foldresume.py:85-100).
fn alias_proof_branch(
    home: &str,
    session: &str,
    aliases: &BTreeSet<&String>,
    regular: &str,
) -> Result<Option<(String, String)>, Error> {
    let store = project_store(home);
    let project = join(&store, basename(&dirname(regular)));
    let canonical = project_transcript(&project, home, session)?;
    let mut every = true;
    for alias in aliases {
        match direct_project_alias(alias, &store, &canonical) {
            Ok(true) => {}
            // A vanished or unreadable link leaves no source proof (foldresume.py:97-98).
            Ok(false) | Err(_) => {
                every = false;
                break;
            }
        }
    }
    Ok(every.then_some((project, canonical)))
}

/// One direct file link, in a real project folder, to the one regular copy (foldresume.py:103-115). The link text is
/// resolved, not matched: the harness may write it through any spelling of the config home.
fn direct_project_alias(alias: &str, store: &str, canonical: &str) -> std::io::Result<bool> {
    let parent = dirname(alias);
    if realpath(&parent) != join(store, basename(&parent)) {
        return Ok(false);
    }
    let text = std::fs::read_link(alias)?;
    let named = join(&parent, &text.to_string_lossy());
    Ok(basename(&named) == basename(canonical) && !is_link(&named) && realpath(&named) == canonical)
}

/// The line that moves the pane onto `session`: Claude's `/resume`, or the family adapter's own contract, refused by
/// name when the family has none (foldresume.py:160-167; foldport.py `resume_line`).
pub fn resume_line(target: &Target, session: &str) -> Result<String, Error> {
    let Some(port) = &target.port else { return Ok(format!("/resume {session}")) };
    match port.resume {
        Some(template) if !template.is_empty() => Ok(template.replace("{session}", session)),
        _ => Err(Error::refused(format!(
            "{} sessions have no in-pane resume contract; the placed fold is recorded — relaunch through the family's \
             adapter or treat it as succession",
            port.cv.unwrap_or_default()
        ))),
    }
}

/// The fold port of the family serving `record`, or `None` (harnesses.py `fold_port`): `None` is the capability gate.
pub fn fold_port(record: &Map<String, Value>) -> Option<FoldPort> {
    recipe::family_of(record).and_then(|family| family.port).filter(|port| port.cv.is_some())
}

/// The true window `seat.model_windows` names for `model` (`<model>=<tokens>`, the last valid word winning), else
/// `None` (harnesses.py `model_window`).
pub fn model_window(settings: &dyn Settings, model: Option<&str>) -> Option<i64> {
    let model = model?;
    let Ok(Value::Array(words)) = settings.get(MODEL_WINDOWS_KEY) else { return None };
    let mut found = None;
    for word in words {
        let word = match word {
            Value::String(text) => text,
            other => other.to_string(),
        };
        if let Some((name, tokens)) = word.rsplit_once('=') {
            if name == model && !tokens.is_empty() && tokens.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(tokens) = tokens.parse::<i64>() {
                    if tokens > 0 {
                        found = Some(tokens);
                    }
                }
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------------------------------------------------
// The window rule (foldresume.py:186-249)
// ---------------------------------------------------------------------------------------------------------------------

/// Python's `round` of a float: half to even.
fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let diff = value - floor;
    let rounded = if diff > 0.5 || (diff == 0.5 && floor % 2.0 != 0.0) { floor + 1.0 } else { floor };
    rounded as i64
}

fn whole(value: Option<&Value>) -> Option<i64> {
    value.filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64)
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// The seat's main census rows (a main by its own seat, procs.py:796-800), the slice own_window reads.
fn seat_rows<'c>(census: &'c Census, seat: &str) -> Vec<&'c Row> {
    let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
    census.rows.iter().filter(|row| pids.contains(&row.pid)).collect()
}

/// The seat's own window among its rows (proctree.own_window through lifecycle's port of it).
fn own_window<'c>(record: &Map<String, Value>, rows: &[&'c Row]) -> Result<Vec<&'c Row>, String> {
    let evidence = SeatRecord {
        session: text(record, "session").map(str::to_owned),
        session_pid: whole(record.get("session_pid")),
        rest: record.get("handle").map(|handle| Map::from_iter([("handle".to_owned(), handle.clone())])).unwrap_or_default(),
        ..SeatRecord::default()
    };
    let projected: Vec<ProcessRow> = rows
        .iter()
        .map(|row| ProcessRow {
            pid: i64::from(row.pid),
            session: row.session.clone(),
            pane: row.pane.clone(),
            child: row.child,
            headless: row.headless,
            cli: row.cli,
            seat: row.seat.clone(),
            home: row.home.clone(),
            comm: Some(row.comm.clone()),
        })
        .collect();
    let pids = lifecycle::own_window(&evidence, &projected)?;
    Ok(pids.iter().filter_map(|pid| rows.iter().copied().find(|row| i64::from(row.pid) == *pid)).collect())
}

/// One window rule for supplied folds and rollback (foldresume.py:186-249): the live process's declared window, else
/// the record's for this session, else `seat.model_windows` for its model, else `seatconfig.auto_compact_window`. A
/// declared window the session has already outgrown is not its window: that source is passed over, saying why.
pub fn context_window(
    verbs: &dyn Verbs,
    seat: &str,
    record: Option<&Map<String, Value>>,
    session: &str,
    target: Option<&Target>,
    observed: Option<i64>,
) -> Result<(i64, String), Error> {
    let Some(record) = record.filter(|record| !record.contains_key("error")) else {
        return Err(Error::refused("the seat record is unknown; so is its context window"));
    };
    let settings = verbs.settings();
    if let Some(port) = fold_port(record) {
        // The family's adapter names its own window; a port without one is capability-gated, never sized by a Claude
        // default.
        let name = text(record, "cli")
            .filter(|s| !s.is_empty())
            .or_else(|| text(record, "family").filter(|s| !s.is_empty()))
            .or(port.cv)
            .unwrap_or_default()
            .to_owned();
        if let Some(window) = port.window.filter(|window| *window > 0) {
            return Ok((window, format!("the {name} family's fold port window")));
        }
        if port.writer.is_some() {
            let model = text(record, "model");
            if let Some(window) = model_window(settings, model) {
                return Ok((window, format!("seat.model_windows for {}", model.unwrap_or_default())));
            }
        }
        return Err(Error::refused(format!(
            "the {name} family's fold port names no context window; its fold trigger is unmeasured"
        )));
    }
    let census = verbs.census(seat, record, false).ok().filter(Census::complete);
    let home = text(record, "config_home");
    let live: BTreeSet<i64> = census
        .as_ref()
        .map(|census| seat_rows(census, seat))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            !row.child
                && row.session.as_deref() == Some(session)
                && target.is_none_or(|t| (i64::from(row.pid), row.starttime as i64) == (t.pid, t.birth))
        })
        .filter_map(|row| verbs.process_window(row, home))
        .collect();
    let mut seen = observed;
    let mut passed: Vec<String> = Vec::new();
    let mut outgrown = |window: i64, what: &str, passed: &mut Vec<String>| -> bool {
        let tokens = *seen.get_or_insert_with(|| verbs.observed_context(record, session).unwrap_or(0));
        if tokens > window {
            passed.push(format!(
                "{what} window {window} is below the observed {}k: not binding",
                round_half_even(tokens as f64 / 1000.0)
            ));
            return true;
        }
        false
    };
    let said = |why: &str, passed: &[String]| -> String {
        std::iter::once(why.to_owned()).chain(passed.iter().cloned()).collect::<Vec<_>>().join("; ")
    };
    if live.len() == 1 {
        let window = *live.iter().next().unwrap_or(&0);
        if !outgrown(window, "env", &mut passed) {
            return Ok((window, "the live process's window".to_owned()));
        }
    }
    if text(record, "window_session") == Some(session) {
        if let Some(held) = whole(record.get("context_window")).filter(|held| *held > 0) {
            if !outgrown(held, "record", &mut passed) {
                return Ok((held, said("the record's window", &passed)));
            }
        }
    }
    if let Some(model) = text(record, "model").filter(|model| !model.is_empty()) {
        if let Some(window) = model_window(settings, Some(model)) {
            return Ok((window, said("seat.model_windows", &passed)));
        }
    }
    let fallback = settings.number(AUTO_COMPACT_WINDOW_KEY).map_err(Error::from)?;
    Ok((fallback as i64, said("seatconfig.auto_compact_window", &passed)))
}

// ---------------------------------------------------------------------------------------------------------------------
// What the transcript itself says: its observed context and its Code Mode marker
// ---------------------------------------------------------------------------------------------------------------------

/// A JSON whole number as Python's `int(x or 0)` reads a usage count: a float is truncated, digits parse, else 0.
fn count(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map_or(0, |f| f as i64)),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// What a transcript's tail says of the seat's context (compaction.py:2266-2307 `context_reading`): the tokens, where they
/// came from (`usage` or `compact_boundary`), the record's stamp, and the model the newest main-chain request ran
/// (`""` when none answered). The autocompact gauge prints all four; the fold reads the tokens alone.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub tokens: Option<i64>,
    pub kind: Option<&'static str>,
    pub at: Option<f64>,
    pub model: Value,
}

/// A record's `timestamp` as compaction.py `_epoch` reads it (`datetime.fromisoformat`), else `None`.
fn stamp(record: &Map<String, Value>) -> Option<f64> {
    text(record, "timestamp").and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
}

/// The seat's context now (compaction.py:2266-2307 `context_reading`, its tokens through `context_tokens`): the newest
/// main-chain request's prompt (input + cache read + cache write, `iterations[-1]` first, as the harness reads it), or a
/// newer compact boundary's `postTokens`; no tokens when the lines hold neither or do not read.
pub fn context_reading(lines: &[String]) -> Reading {
    let mut boundary: Option<(Option<i64>, Option<f64>)> = None;
    for line in lines.iter().rev() {
        if !line.contains("\"usage\"") && !line.contains("compact_boundary") {
            continue;
        }
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else { continue };
        if record.get("isSidechain").is_some_and(|flag| flag.as_bool() == Some(true) || flag.as_i64().is_some_and(|n| n != 0)) {
            continue;
        }
        if text(&record, "subtype") == Some("compact_boundary") {
            if boundary.is_none() {
                boundary = Some((whole(record.get("compactMetadata").and_then(|meta| meta.get("postTokens"))), stamp(&record)));
            }
            continue;
        }
        let message = record.get("message").and_then(Value::as_object);
        let usage = message.and_then(|message| message.get("usage")).and_then(Value::as_object);
        let synthetic = message.and_then(|message| text(message, "model")) == Some("<synthetic>");
        let (Some(message), Some(usage), false, Some("assistant")) = (message, usage, synthetic, text(&record, "type")) else { continue };
        let iterations: Vec<&Map<String, Value>> = usage
            .get("iterations")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_object)
                    .filter(|row| matches!(text(row, "type"), Some("message" | "fallback_message")))
                    .collect()
            })
            .unwrap_or_default();
        let source = iterations.last().copied().unwrap_or(usage);
        let tokens: i64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
            .iter()
            .map(|key| count(source.get(*key)))
            .fold(0i64, i64::saturating_add);
        if tokens == 0 {
            continue;
        }
        let model = message.get("model").filter(|model| crate::pytext::py_truthy(Some(model))).cloned().unwrap_or_else(|| Value::from(""));
        return match boundary {
            Some((tokens, at)) => Reading { tokens, kind: Some("compact_boundary"), at, model },
            None => Reading { tokens: Some(tokens), kind: Some("usage"), at: stamp(&record), model },
        };
    }
    match boundary {
        Some((tokens, at)) => Reading { tokens, kind: Some("compact_boundary"), at, model: Value::from("") },
        None => Reading { tokens: None, kind: None, at: None, model: Value::from("") },
    }
}

/// The seat's context now: [`context_reading`]'s tokens over the last `scan_bytes` of `path`; `None` when they hold
/// none or the file does not read.
pub fn context_tokens(path: &str, scan_bytes: u64) -> Option<i64> {
    context_reading(&crate::gather::tail_lines(Path::new(path), scan_bytes)?).tokens
}

/// The refusal for a Code Mode original no proved Code Mode window can take (sessionfold.py:4324
/// `CODE_MODE_RESUME_REFUSAL`).
pub const CODE_MODE_RESUME_REFUSAL: &str = "the transcript requires Code Mode, but the bound window has no proved Code Mode \
     startup capability; keep the original and use a compatible window";

/// The session's own native Code Mode marker, the last one it owns winning (sessionfold.py:4328-4351
/// `_owned_mode`/`transcript_mode`): `Some(on)` from a `repl-mode` row of this session off the side chain, `None` for
/// none. A transcript that will not open is an error, never "no marker".
pub fn transcript_mode(path: &str, session: &str) -> Result<Option<bool>, Error> {
    use std::io::BufRead;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let stream = fleetd_infra::fs::open_no_follow(Path::new(path), &mut options, true)
        .map_err(|e| Error::unreadable(format!("{path}: {e}")))?;
    let meta = stream.metadata().map_err(|e| Error::unreadable(format!("{path}: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(Error::unreadable(format!("{path}: not a regular file")));
    }
    let mut mode = None;
    for raw in std::io::BufReader::new(stream).split(b'\n') {
        let raw = raw.map_err(|e| Error::unreadable(format!("{path}: {e}")))?;
        if !raw.windows(9).any(|w| w == b"repl-mode") && !raw.windows(2).any(|w| w == b"\\u") {
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&raw) else { continue };
        let owned = text(&row, "type") == Some("repl-mode")
            && text(&row, "sessionId") == Some(session)
            && row.get("isSidechain").is_none_or(|flag| flag == &Value::Bool(false));
        if let (true, Some(on)) = (owned, row.get("replMode").and_then(Value::as_bool)) {
            mode = Some(on);
        }
    }
    Ok(mode)
}

// ---------------------------------------------------------------------------------------------------------------------
// The live target (foldresume.py:252-339)
// ---------------------------------------------------------------------------------------------------------------------

/// The seat's local record, or why it is unknown (foldresume.py:274-277).
fn local_record(verbs: &dyn Verbs, seat: &str) -> Option<Map<String, Value>> {
    let record = verbs.record(seat).ok().flatten()?;
    let whole = Value::Object(record.clone());
    (!record.contains_key("error") && census::remote_node(&whole).is_none()).then_some(record)
}

/// A current local pane proved by terminal leader and safe turn state, not a remembered handle (foldresume.py:252-261).
/// A ported family's target comes from its adapter's own proof. `recovery` admits an ERRORED turn; `destination`
/// refuses when another process already holds it.
pub fn live_target(
    verbs: &dyn Verbs,
    seat: &str,
    recovery: bool,
    destination: Option<&str>,
) -> Result<Target, Error> {
    if let Some(record) = verbs.record(seat).ok().flatten() {
        if let Some(port) = fold_port(&record) {
            return verbs.port_target(seat, &record, &port, recovery, destination);
        }
    }
    bind_target(verbs, seat, recovery, destination)
}

/// gen3 `_target` (foldresume.py:274-318), its idle and recovery paths.
fn bind_target(verbs: &dyn Verbs, seat: &str, recovery: bool, destination: Option<&str>) -> Result<Target, Error> {
    let Some(record) = local_record(verbs, seat) else {
        return Err(Error::refused("the seat's local record is unknown"));
    };
    match lifecycle::admission_reason(&Value::Object(record.clone())) {
        Ok(None) => {}
        Ok(Some(parked)) | Err(parked) => return Err(Error::refused(parked)),
    }
    let census = match verbs.census(seat, &record, true) {
        Ok(census) if census.complete() => census,
        _ => return Err(Error::refused("the live process census is incomplete")),
    };
    if let Some(destination) = destination {
        if census.rows.iter().any(|row| row.session.as_deref() == Some(destination)) {
            return Err(Error::refused("another process already holds the destination session"));
        }
    }
    let windows = own_window(&record, &seat_rows(&census, seat)).map_err(Error::refused)?;
    if windows.len() != 1 {
        return Err(Error::refused("no unique live window belongs to this seat"));
    }
    let proc = windows[0];
    let home = text(&record, "config_home").unwrap_or_default();
    let cwd = proc.cwd.as_deref().unwrap_or_default();
    let session = proc.session.as_deref().unwrap_or_default();
    let (pid, birth, leader) = (i64::from(proc.pid), proc.starttime as i64, proc.leader.map(i64::from).unwrap_or(0));
    let proc_home = proc.home.as_deref().filter(|home| !home.is_empty());
    if home.is_empty()
        || !home.starts_with('/')
        || cwd.is_empty()
        || !cwd.starts_with('/')
        || proc_home.is_none_or(|own| realpath(own) != realpath(home))
        || proc.session_via != Some("harness")
        || proc.session_shared
        || !census::valid_session_id(session)
        || pid <= 0
        || birth <= 0
        || leader <= 0
    {
        return Err(Error::refused("the live process, session and config home do not bind"));
    }
    let home = realpath(home);
    let turn = verbs.hook_turn(session, &home);
    // The alias proof is a path proof, so it holds whatever the turn: the turn gates the pane switch below, not which
    // file is the source (foldresume.py:296-300, 11-29).
    let (project, source) = session_transcript(&home, session, Some(cwd), false)?;
    if realpath(&project) != project || !is_dir(&project) {
        return Err(Error::refused("the live project's session directory does not bind"));
    }
    let turn = turn.as_deref();
    if turn != Some(IDLE) && !(recovery && turn == Some(ERRORED)) {
        return Err(Error::refused(not_idle(turn)));
    }
    let host_name = match text(&record, "pane_host").filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => verbs.settings().text(PANE_HOST_KEY)?,
    };
    let panes = verbs.host(&host_name)?.list(None)?;
    let pane = match host::pane_of(Some(leader), proc.pane.as_deref(), &panes) {
        Some(pane) if pane.leader == Some(leader) => pane.handle.clone(),
        _ => return Err(Error::refused("the process does not bind a live pane")),
    };
    Ok(Target { host: host_name, pane, pid, birth, leader, home, project, session: session.to_owned(), source, port: None })
}

/// A fresh observation of the new session on the original process and terminal, not just a successful send
/// (foldresume.py:321-339).
pub fn observed_resume(verbs: &dyn Verbs, seat: &str, target: &Target, session: &str) -> bool {
    let Some(record) = local_record(verbs, seat) else { return false };
    let host_name = match text(&record, "pane_host").filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => match verbs.settings().text(PANE_HOST_KEY) {
            Ok(name) => name,
            Err(_) => return false,
        },
    };
    let admitted = matches!(lifecycle::admission_reason(&Value::Object(record.clone())), Ok(None));
    let home_binds = text(&record, "config_home").is_some_and(|home| !home.is_empty() && realpath(home) == target.home);
    if !admitted || !home_binds || host_name != target.host {
        return false;
    }
    let Ok(census) = verbs.census(seat, &record, true) else { return false };
    if !census.complete() {
        return false;
    }
    let Ok(windows) = own_window(&record, &seat_rows(&census, seat)) else { return false };
    if windows.len() != 1 {
        return false;
    }
    let proc = windows[0];
    if (i64::from(proc.pid), proc.starttime as i64, proc.leader.map(i64::from), proc.session.as_deref())
        != (target.pid, target.birth, Some(target.leader), Some(session))
    {
        return false;
    }
    if proc.session_via != Some("harness")
        || proc.session_shared
        || proc.home.as_deref().is_none_or(|own| own.is_empty() || realpath(own) != target.home)
        || proc.cwd.as_deref().is_none_or(str::is_empty)
    {
        return false;
    }
    match session_transcript(&target.home, session, None, false) {
        Ok((project, _)) if project == target.project => {}
        _ => return false,
    }
    let Ok(host) = verbs.host(&target.host) else { return false };
    let Ok(panes) = host.list(None) else { return false };
    host::pane_of(proc.leader.map(i64::from), proc.pane.as_deref(), &panes)
        .is_some_and(|pane| pane.handle == target.pane && pane.leader == Some(target.leader))
}

// ---------------------------------------------------------------------------------------------------------------------
// Typing the line (foldresume.py:342-420, 582-676; recut.py:28-122)
// ---------------------------------------------------------------------------------------------------------------------

/// A custody check run at a delivery step: `Err(words)` refuses with nothing of the line typed.
pub type Check<'a> = &'a dyn Fn() -> Result<(), String>;

/// The agent the host names in this pane (`hosts.agent`), `None` when unread.
fn agent_of(host: &dyn PaneHost, handle: &str) -> Option<String> {
    host.list(None).ok()?.into_iter().find(|row| row.handle == handle).and_then(|row| row.agent)
}

/// A screen string or a fixed refusal that never carries host diagnostics, which may quote input (recut.py:51-62),
/// from one draft read already made.
fn read_input(read: Option<Draft>) -> Result<String, String> {
    match read {
        None => Err("its input box cannot be read".to_owned()),
        Some(Err(_)) => Err("its input box could not be read".to_owned()),
        Some(Ok((value, DraftState::String))) => Ok(value),
        Some(Ok(_)) => Err("its input box is unknown".to_owned()),
    }
}

/// The box clock over the verbs' own time.
fn box_send(
    verbs: &dyn Verbs,
    host: &dyn PaneHost,
    handle: &str,
    text: &str,
    why: &str,
    stash: bool,
    ready: Option<&mut dyn FnMut() -> Option<String>>,
) -> Result<(), String> {
    let settings = verbs.settings();
    let mut limits = || match (settings.number(GRACE_KEY), settings.number(CAP_KEY)) {
        (Ok(grace), Ok(cap)) => Ok((grace, cap)),
        (Err(err), _) | (_, Err(err)) => Err(format!("pane send not confirmed ({err})")),
    };
    let mut sleep = |seconds: f64| verbs.sleep(seconds);
    let mut now = || verbs.now();
    let mut clock = BoxClock { sleep: &mut sleep, now: &mut now };
    let mut ready = ready;
    let mut check = |_now: f64| match ready.as_mut().and_then(|ready| ready()) {
        Some(refused) => Err(refused),
        None => Ok(()),
    };
    host::boxed_send_limits(host, handle, text, &mut limits, why, stash, &mut clock, Some(&mut check))
}

/// recut.type_into_empty (recut.py:85-122) with its default box and no reserve: type one line into a proved empty
/// input. A Claude Code pane's box is not read for emptiness; it is asked whether a person is present, and a person
/// gets the line through the notice-and-stash box. A custody refusal reads `ValueError: <words>`, as gen3's catch-all
/// spells it.
fn type_into_empty(
    verbs: &dyn Verbs,
    host: &dyn PaneHost,
    handle: &str,
    text: &str,
    before_send: Check<'_>,
    after_draft: Check<'_>,
    transcript: Option<&str>,
) -> Result<(), String> {
    let counts = host::draft_counts(agent_of(host, handle).as_deref());
    let refusal = || -> Result<(), String> {
        if !counts {
            return Ok(());
        }
        match host.draft(handle) {
            None => Err("its input box cannot be read".to_owned()),
            Some(Err(err)) => Err(format!("HostError: {err}")),
            Some(Ok((_, state))) if !state.is_string() => Err("its input box is unknown".to_owned()),
            Some(Ok((value, _))) if !value.is_empty() => Err("its input box holds text".to_owned()),
            Some(Ok(_)) => Ok(()),
        }
    };
    let custody = |check: Check<'_>| check().map_err(|why| format!("ValueError: {why}"));
    refusal()?;
    custody(before_send)?;
    refusal()?;
    custody(after_draft)?;
    if !counts {
        let settings = verbs.settings();
        let (prompt_s, settle_s) = match (settings.number(PROMPT_KEY), settings.number(SETTLE_KEY)) {
            (Ok(prompt), Ok(settle)) => (prompt, settle),
            (Err(err), _) | (_, Err(err)) => return Err(format!("HostError: {err}")),
        };
        let owner_prompt_at = transcript.filter(|_| prompt_s > 0.0).and_then(|path| verbs.owner_prompt_at(path));
        let mut read = || host.draft(handle).unwrap_or(Err(HostError::unreadable("no draft slot")));
        let mut sleep = |seconds: f64| verbs.sleep(seconds);
        let person = host::attended(&mut read, owner_prompt_at, Some(prompt_s), settle_s, verbs.now(), &mut sleep);
        if person.is_some() {
            return box_send(verbs, host, handle, text, BOX_WHY, true, None);
        }
    }
    host.send(handle, text, true).map_err(|err| unsent(&err, "pane send not confirmed (HostError)"))
}

/// Why a line did not go in: gen3's words, or the host's own when it typed nothing because the pane is at its CLI's question.
fn unsent(err: &HostError, gen3: &str) -> String {
    if err.code() == Some(crate::cliprompt::ASKING) { err.to_string() } else { gen3.to_owned() }
}

/// The conditional send's answer, mapped to gen3's words (foldresume.py:367-375).
fn guarded_send(host: &dyn PaneHost, target: &Target, expected: &str, text: &str) -> Result<(), String> {
    match host.send_fold_input(&target.pane, target.leader, expected, text, true) {
        Ok(true) => Ok(()),
        Ok(false) => Err("atomic composer submit refused; no machine line was sent".to_owned()),
        Err(err) => Err(unsent(&err, "guarded pane delivery not confirmed (HostError)")),
    }
}

/// Type `text` + Enter into the proved pane (foldresume.py:342-379). A host with the conditional send re-reads the
/// composer as its last check and submits only while it still reads what the guard saw; a host without one keeps the
/// read-then-send typer.
///
/// A host that reads the composer field itself (Orca) and names no draft for the box is an idle Claude composer
/// (Orca 1.4.258), not an unknown one: the box's one-key probe proves it empty and the line follows, never its
/// notice or stash, so the line still goes only into a box proved empty (divergence `fold-line-probes-unnamed-box`;
/// gen3 cured this for autofold's box and the continue line only, e21a306fa1 and 68ea735387, and its hand-run
/// fold --from and fold undo still refuse "its input box is unknown").
#[allow(clippy::too_many_arguments)]
fn submit_line(
    verbs: &dyn Verbs,
    target: &Target,
    text: &str,
    why: &str,
    before_send: Check<'_>,
    after_draft: Check<'_>,
    transcript: Option<&str>,
) -> Result<(), String> {
    let host = verbs.host(&target.host).map_err(|err| format!("HostError: {err}"))?;
    if !host.conditional_send() {
        return type_into_empty(verbs, &*host, &target.pane, text, before_send, after_draft, transcript);
    }
    let read = host.draft(&target.pane);
    if host.reads_composer() && matches!(read, Some(Ok((_, DraftState::Missing)))) {
        let mut last = || before_send().and_then(|()| after_draft()).err();
        return box_send(verbs, &*host, &target.pane, text, why, false, Some(&mut last));
    }
    let value = read_input(read)?;
    if host::draft_counts(agent_of(&*host, &target.pane).as_deref()) && !value.is_empty() {
        return Err("its input box holds text".to_owned());
    }
    before_send()?;
    after_draft()?;
    guarded_send(&*host, target, &value, text)
}

/// Type a Claude seat's line through the notice-and-stash box, whatever the host reads in its box (foldresume.py:382-420).
/// A host that does not read the composer field itself keeps its conditional send. The custody checks are the box's
/// last step before the line: a source that moved refuses with nothing of the line typed and the stash given back.
#[allow(clippy::too_many_arguments)]
fn boxed_line(
    verbs: &dyn Verbs,
    host: &dyn PaneHost,
    target: &Target,
    text: &str,
    ready: Check<'_>,
    files_unchanged: Check<'_>,
    why: &str,
    stash: bool,
) -> Result<(), String> {
    if !host.reads_composer() {
        return submit_line(verbs, target, text, why, ready, files_unchanged, Some(&target.source));
    }
    let mut last = || ready().and_then(|()| files_unchanged()).err();
    box_send(verbs, host, &target.pane, text, why, stash, Some(&mut last))
}

/// Queue one post-fold continue line through the host's guarded typing path, preserving any visible human draft
/// (foldresume.py:582-635). An unnamed Orca empty box is proved by the box's one-key probe, never its stash.
fn continue_delivery(
    verbs: &dyn Verbs,
    host: &dyn PaneHost,
    target: &Target,
    ready: Check<'_>,
    final_check: Check<'_>,
) -> Result<(), String> {
    let (raw, state) = match host.draft(&target.pane) {
        None => return Err("its input box cannot be read".to_owned()),
        Some(Err(_)) => return Err("its input box could not be read".to_owned()),
        Some(Ok(read)) => read,
    };
    if state == DraftState::String && !raw.is_empty() {
        return Err("its input box holds text".to_owned());
    }
    if state == DraftState::Missing && host.reads_composer() {
        return boxed_line(verbs, host, target, CONTINUE_LINE, ready, final_check, CONTINUE_WHY, false);
    }
    if state != DraftState::String {
        return Err("its input box is unknown".to_owned());
    }
    if host.conditional_send() {
        ready()?;
        final_check()?;
        final_check()?;
        return guarded_send(host, target, "", CONTINUE_LINE);
    }
    type_into_empty(verbs, host, &target.pane, CONTINUE_LINE, ready, final_check, None)
}

/// The hold gate every typer shares (holdtell.refuse): a held seat is told once and typed nothing.
fn refuse_held(verbs: &dyn Verbs, seat: &str) -> Result<(), Error> {
    match host::hold_gate(verbs.holds(), seat) {
        Hold::Clear => Ok(()),
        Hold::Held { why, episode } => {
            verbs.tell_held(seat, &why, &episode);
            Err(Error::refused(format!("the seat is held: {why}")))
        }
    }
}

/// The seat's hook counters for `session` (state.py `counters_path`): `<global>/.state/reflex-state/<key>/counters.json`.
fn counters_path(global_dir: &Path, session: &str) -> PathBuf {
    let key: String = session
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(80)
        .collect();
    global_dir.join(".state").join("reflex-state").join(key).join("counters.json")
}

/// Queue [`CONTINUE_LINE`] into the target pane right after a placed fold's resume is confirmed (foldresume.py:638-660).
pub fn continue_pane(
    verbs: &dyn Verbs,
    seat: &str,
    target: &Target,
    session: &str,
    admit: &dyn Fn() -> Option<String>,
) -> Result<(), Error> {
    if !census::valid_session_id(session) || session == target.session {
        return Err(Error::refused("the destination is not a different session ID"));
    }
    let _custody = record::enter_custody(&verbs.chat_dir(), seat)?;
    let counters = counters_path(&verbs.global_dir(), session);
    let runtime = counters.with_file_name("runtime-session.json");
    let ready = || -> Result<(), String> {
        if let Some(why) = admit() {
            return Err(why);
        }
        if !observed_resume(verbs, seat, target, session) {
            return Err("the destination no longer holds the original process and pane".to_owned());
        }
        // A turn record (UserPromptSubmit, Stop, tool hooks) means the seat is in or past a turn: never type into it.
        if lexists(&counters) || lexists(&runtime) {
            return Err("the destination already has a turn record; no continue line is needed".to_owned());
        }
        Ok(())
    };
    refuse_held(verbs, seat)?;
    ready().map_err(Error::refused)?;
    let host = verbs.host(&target.host)?;
    continue_delivery(verbs, &*host, target, &ready, &ready).map_err(Error::refused)
}

// ---------------------------------------------------------------------------------------------------------------------
// The way back (foldresume.py:728-795)
// ---------------------------------------------------------------------------------------------------------------------

/// Where a placed fold's way back lives: `<global>/.state/fold-transitions/<fold>.json`.
pub fn way_back_path(global_dir: &Path, session: &str) -> PathBuf {
    global_dir.join(".state").join(TRANSITIONS).join(format!("{session}.json"))
}

/// register.atomic_json: one receipt written whole, sorted keys, one trailing newline, private from creation, its
/// folder made 0700.
fn atomic_json(path: &Path, value: &Value) -> Result<(), Error> {
    use std::os::unix::fs::DirBuilderExt;
    let parent = path.parent().ok_or_else(|| Error::unreadable("the way back has no folder"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| Error::unreadable(format!("{}: {e}", parent.display())))?;
    let bytes = fleetd_infra::pyjson::dumps_value(value, None, true) + "\n";
    fleetd_infra::fs::replace_atomic(path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| Error::unreadable(format!("{}: {e}", path.display())))
}

fn optional(value: Option<i64>) -> Value {
    value.map(Value::from).unwrap_or(Value::Null)
}

/// Persist the previous session before sending; an unused receipt cannot target an unrelated live session
/// (foldresume.py:732-737).
pub fn record_way_back(
    global_dir: &Path,
    seat: &str,
    target: &Target,
    new_session: &str,
    harness_size: Option<i64>,
) -> Result<(), Error> {
    if !valid_session_segment(new_session) {
        return Err(Error::refused("the fold session ID does not bind"));
    }
    let row = serde_json::json!({
        "v": 1, "seat": seat, "config_home": target.home, "project": target.project, "fold": new_session,
        "previous": target.session, "source": target.source, "harness_size": optional(harness_size),
    });
    atomic_json(&way_back_path(global_dir, new_session), &row)
}

/// A placed destination's receipt with the time it was written. This does not prove the seat switched.
#[derive(Debug, Clone, PartialEq)]
pub struct Transition {
    pub row: Map<String, Value>,
    /// The receipt's mtime, epoch seconds.
    pub at: f64,
}

/// Python's `row.get("v") != 1`: a JSON 1, 1.0 or true is one.
fn is_one(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

/// Read a placed destination's receipt and its timestamp together (foldresume.py:755-783). An absent receipt is
/// [`Error::NotFound`], an unreadable one [`Error::Unreadable`], one that binds another seat or fold [`Error::Refused`];
/// each carries gen3's words.
pub fn read_transition(global_dir: &Path, seat: &str, session: &str) -> Result<Transition, Error> {
    use std::io::Read;
    if !valid_session_segment(session) {
        return Err(Error::refused("the fold session ID does not bind"));
    }
    const NO_WAY_BACK: &str = "no readable way back for the live fold";
    const MAX_TRANSITION_BYTES: u64 = 1 << 20;
    let path = way_back_path(global_dir, session);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let stream = match fleetd_infra::fs::open_no_follow(&path, &mut options, true) {
        Ok(stream) => stream,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::not_found(NO_WAY_BACK)),
        Err(_) => return Err(Error::unreadable(NO_WAY_BACK)),
    };
    let info = stream.metadata().map_err(|_| Error::unreadable(NO_WAY_BACK))?;
    if !info.file_type().is_file() {
        return Err(Error::unreadable(NO_WAY_BACK));
    }
    let mut raw = Vec::new();
    stream.take(MAX_TRANSITION_BYTES + 1).read_to_end(&mut raw).map_err(|_| Error::unreadable(NO_WAY_BACK))?;
    if raw.len() as u64 > MAX_TRANSITION_BYTES {
        return Err(Error::unreadable(NO_WAY_BACK));
    }
    let row = match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(row)) => row,
        Ok(_) => return Err(Error::refused("the way back is not a receipt")),
        Err(_) => return Err(Error::unreadable(NO_WAY_BACK)),
    };
    let previous = text(&row, "previous");
    let ported = row.get("port").is_some_and(|port| !port.is_null());
    let previous_binds = match previous {
        Some(previous) if ported => !previous.trim().is_empty() && previous != session,
        Some(previous) => census::valid_session_id(previous) && previous != session,
        None => false,
    };
    if !is_one(row.get("v")) || text(&row, "seat") != Some(seat) || text(&row, "fold") != Some(session) || !previous_binds
    {
        return Err(Error::refused("the way back does not bind this seat and fold session"));
    }
    let at = info.mtime() as f64 + info.mtime_nsec() as f64 / 1e9;
    Ok(Transition { row, at })
}

/// The session the seat came from, proved against this seat's live binding (foldresume.py:786-795).
pub fn way_back(global_dir: &Path, seat: &str, target: &Target) -> Result<String, Error> {
    let transition = read_transition(global_dir, seat, &target.session)?;
    let row = &transition.row;
    let previous = text(row, "previous").unwrap_or_default().to_owned();
    if row.get("port").is_some_and(|port| !port.is_null()) {
        let cv = target.port.as_ref().and_then(|port| port.cv);
        if cv.is_none() || row.get("port").and_then(Value::as_str) != cv {
            return Err(Error::refused("the way back does not bind this seat's family adapter"));
        }
        return Ok(previous);
    }
    let unbound = || Error::refused("the way back does not bind this seat, project and original session");
    if text(row, "config_home") != Some(target.home.as_str()) || text(row, "project") != Some(target.project.as_str()) {
        return Err(unbound());
    }
    if Some(project_transcript(&target.project, &target.home, &previous)?.as_str()) != text(row, "source") {
        return Err(unbound());
    }
    Ok(previous)
}

/// The fold sensor's receipt for a seat's live session (seathealthread.py:1020-1037): `Ok(None)` when the seat names no
/// session or no receipt binds it to this seat, `Err(why)` when the receipt would not read (UNKNOWN, never "no fold").
pub fn fold_receipt(global_dir: &Path, seat: &str, session: Option<&str>) -> Result<Option<FoldReceipt>, String> {
    let Some(session) = session.filter(|session| !session.is_empty()) else { return Ok(None) };
    match read_transition(global_dir, seat, session) {
        Ok(transition) => Ok(Some(FoldReceipt {
            at: transition.at,
            new_session: session.to_owned(),
            harness_size: whole(transition.row.get("harness_size")),
        })),
        Err(Error::Unreadable(why)) => Err(why),
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The request (foldresume.py:797-886)
// ---------------------------------------------------------------------------------------------------------------------

/// What a request re-proves beyond admission and the source stamp (foldresume.py:797-798).
#[derive(Default)]
pub struct Request<'a> {
    /// `fold undo`: the destination is the original, sized against the seat's window before it is typed.
    pub undo: bool,
    /// A rescuer's `fold --from`: an ERRORED turn is admitted.
    pub recovery: bool,
    /// The caller's own last check (`fold undo`'s same-receipt check).
    pub before_send: Option<Check<'a>>,
    /// The destination stamp the caller verified; a changed destination refuses.
    pub checked_destination: Option<Stamp>,
    /// The window the caller sized the fold against; a changed window refuses.
    pub checked_window: Option<i64>,
}

/// Re-prove admission, source bytes and pane under custody, then type exactly one slash command (foldresume.py:797-886).
/// The line is typed only into a box the delivery proves empty; a ported family's line is the automatic pass's, which
/// gen5 does not carry, so it refuses by name.
pub fn request(
    verbs: &dyn Verbs,
    seat: &str,
    target: &Target,
    stamp: Stamp,
    new_session: &str,
    admit: &dyn Fn() -> Option<String>,
    options: Request<'_>,
) -> Result<(), Error> {
    if let Some(port) = &target.port {
        return Err(Error::refused(format!(
            "a {} fold's resume line requires an automatic fold pass, which fleet 0.1 does not carry; \
             its way back is recorded under the fold's id",
            port.cv.unwrap_or_default()
        )));
    }
    if !census::valid_session_id(new_session) || new_session == target.session {
        return Err(Error::refused("the destination is not a different session ID"));
    }
    let _custody = record::enter_custody(&verbs.chat_dir(), seat)?;
    let advanced = "the source transcript advanced; build a fresh fold or retry from the boundary";
    let unchanged = || -> Result<(), String> {
        if let Some(denied) = admit() {
            return Err(denied);
        }
        let live = live_target(verbs, seat, options.undo || options.recovery, Some(new_session));
        if live.map_err(|err| words(&err))? != *target {
            return Err("the live pane or session changed".to_owned());
        }
        if transcript_stamp(&target.source, None).map_err(|err| words(&err))? != stamp {
            return Err(advanced.to_owned());
        }
        Ok(())
    };
    unchanged().map_err(Error::refused)?;
    // Background work does not stop the request: `/resume` in the same pane keeps the process and every shell and agent
    // it started (foldresume.py:820-821).
    let destination = project_transcript(&target.project, &target.home, new_session)?;
    let dest_stamp = transcript_stamp(&destination, None)?;
    if options.checked_destination.is_some_and(|checked| checked != dest_stamp) {
        return Err(Error::refused("the verified destination transcript changed"));
    }
    let window_now = || -> Result<i64, Error> {
        let record = verbs.record(seat).ok().flatten();
        context_window(verbs, seat, record.as_ref(), &target.session, Some(target), None).map(|(window, _)| window)
    };
    let mut checked_window = options.checked_window;
    if options.undo {
        let window = window_now()?;
        checked_window = Some(window);
        let (size, limit, place) = crate::fold::resumable(&destination, RESUME_TAIL, window as f64)?;
        let Some(size) = size else {
            return Err(Error::refused("the original's resume size is unknown; it was kept"));
        };
        if size >= limit {
            return Err(Error::refused(format!(
                "the original would read {size} tokens ({place}), at or over the {limit} resume limit; it was kept. \
                 Use --from with a smaller fold instead"
            )));
        }
    }
    let ready = || -> Result<(), String> {
        if let Some(before_send) = options.before_send {
            before_send()?;
        }
        unchanged()?;
        if let Some(checked) = checked_window {
            if window_now().map_err(|err| words(&err))? != checked {
                return Err("the seat's context window changed; recheck the fold against it".to_owned());
            }
        }
        Ok(())
    };
    let files_unchanged = || -> Result<(), String> {
        if let Some(denied) = admit() {
            return Err(denied);
        }
        if transcript_stamp(&target.source, None).map_err(|err| words(&err))? != stamp {
            return Err(advanced.to_owned());
        }
        let placed = project_transcript(&target.project, &target.home, new_session).map_err(|err| words(&err))?;
        if placed != destination || transcript_stamp(&destination, None).map_err(|err| words(&err))? != dest_stamp {
            return Err("the destination transcript changed".to_owned());
        }
        Ok(())
    };
    refuse_held(verbs, seat)?;
    let line = resume_line(target, new_session)?;
    submit_line(verbs, target, &line, RESUME_WHY, &ready, &files_unchanged, Some(&target.source)).map_err(Error::refused)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_transcript_rejects_sibling_prefix_and_traversal_session() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-foldres-pt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let home = base.join("home");
        let sub = home.join("projects").join("proj-a");
        let sibling = home.join("projects-evil");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("sess-1.jsonl"), b"{}\n").unwrap();
        let home_s = home.to_string_lossy();
        let sibling_s = sibling.to_string_lossy();
        let sub_s = sub.to_string_lossy();
        assert!(project_transcript(&sibling_s, &home_s, "sess-1").is_err());
        assert!(project_transcript(&sub_s, &home_s, "../../projects-evil/sess-1").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn record_way_back_and_read_transition_reject_traversal() {
        let global = std::env::temp_dir().join(format!("fleetd-seats-w3-foldres-wb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        assert!(record_way_back(&global, "seat-a", &Target::default(), "../escaped", None).is_err());
        assert!(!global.join(".state").join("escaped.json").exists());
        assert!(read_transition(&global, "seat-a", "..").is_err());
        assert!(read_transition(&global, "seat-a", "").is_err());
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn transcript_mode_refuses_fifo() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-foldres-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pipe = dir.join("pipe.jsonl");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        assert!(transcript_mode(&pipe.to_string_lossy(), "sess-1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamp_settled_and_context_tokens_handle_i64_extremes() {
        let stamp = Stamp { dev: 1, ino: 1, size: 1, mtime_ns: i64::MIN, ctime_ns: i64::MIN };
        assert!(stamp.settled(10, 0));
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-foldres-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sess.jsonl");
        let row = json!({
            "type": "assistant",
            "message": {
                "usage": {
                    "input_tokens": i64::MAX,
                    "cache_read_input_tokens": 1,
                    "cache_creation_input_tokens": 0
                }
            }
        });
        std::fs::write(&path, format!("{row}\n")).unwrap();
        assert_eq!(context_tokens(&path.to_string_lossy(), 65_536), Some(i64::MAX));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
