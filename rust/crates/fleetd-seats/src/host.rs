//! Owns: the [`PaneHost`] trait and its orca/tmux/headless/herdr adapters, the pane folder order and
//! location, mounted/parked tabs, orphan reattach, the presence check and the hold gate before typing.

use std::collections::{BTreeMap, BTreeSet};

use crate::Error;

pub mod herdr;
pub mod leaders;
pub mod leftwords;
mod pieces;
pub mod ratelimits;
pub mod t3_waiter;

// ---------------------------------------------------------------------------------------------
// Settings boundary
// ---------------------------------------------------------------------------------------------

/// What the host domain asks of the settings engine: a 4-layer typed lookup by key.
///
/// The engine lives in `fleetd-store` (duty 11); this crate does not depend on it, so a lane may
/// build the PaneHost adapters and test them against a stub. Duty 2's own adapter defaults from the store's shipped
/// catalog file, read as data (`duty.rs` `fleet_setting`). An unreadable or unknown key is an
/// error — the adapters answer it as [`HostError`], never a literal. Implementations must resolve the
/// named default when no layer sets the key; the shipped defaults are asserted here (tests only).
pub trait Settings {
    /// The resolved value of `key`, as JSON, or the reason it could not be resolved.
    fn get(&self, key: &str) -> Result<serde_json::Value, String>;

    /// Authority reads must distinguish an absent override from a failed read or rejected value.
    /// An adapter that only has the display fold cannot answer an admission decision.
    fn get_authority(&self, key: &str) -> Result<serde_json::Value, String> {
        Err(format!("{key}: no authority settings reader is bound"))
    }

    /// A string setting, with the reason it would not resolve as a string.
    fn text(&self, key: &str) -> Result<String, HostError> {
        match self.get(key) {
            Ok(serde_json::Value::String(value)) => Ok(value),
            Ok(other) => Err(HostError::Unreadable(format!(
                "setting {key} is not a string (got {other})"
            ))),
            Err(why) => Err(HostError::Unreadable(format!("setting {key}: {why}"))),
        }
    }

    /// A finite number setting. A non-number, NaN or infinity is unreadable, not a zero.
    fn number(&self, key: &str) -> Result<f64, HostError> {
        match self.get(key) {
            Ok(value) => value.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                HostError::Unreadable(format!("setting {key} is not a finite number (got {value})"))
            }),
            Err(why) => Err(HostError::Unreadable(format!("setting {key}: {why}"))),
        }
    }

    /// A whole-number setting.
    fn count(&self, key: &str) -> Result<i64, HostError> {
        match self.get(key) {
            Ok(serde_json::Value::Number(n)) => n.as_i64().ok_or_else(|| {
                HostError::Unreadable(format!("setting {key} is not a whole number (got {n})"))
            }),
            Ok(other) => Err(HostError::Unreadable(format!(
                "setting {key} is not a number (got {other})"
            ))),
            Err(why) => Err(HostError::Unreadable(format!("setting {key}: {why}"))),
        }
    }

    /// A boolean setting.
    fn flag(&self, key: &str) -> Result<bool, HostError> {
        match self.get(key) {
            Ok(serde_json::Value::Bool(flag)) => Ok(flag),
            Ok(other) => Err(HostError::Unreadable(format!(
                "setting {key} is not a bool (got {other})"
            ))),
            Err(why) => Err(HostError::Unreadable(format!("setting {key}: {why}"))),
        }
    }

    /// A list-of-strings setting (the placement order).
    fn typed_record(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// How old a held pane screen [`PaneHost::tail_held`] may answer from, in seconds (60 s; 0 reads every time).
    /// Overridable by test fixtures via `Settings::pane_tail_ttl_s` or [`crate::duty::DutyTimings::pane_tail_ttl_s`].
    fn pane_tail_ttl_s(&self) -> f64 {
        PANE_TAIL_TTL_DEFAULT_S
    }

    /// Seconds after a typed line's Enter (and after each extra Enter) before reading the screen to confirm submission,
    /// and the maximum wait for `fleet seat key` to read the updated menu cursor (1 s; 0 skips settle waits).
    fn submit_settle_s(&self) -> f64 {
        SUBMIT_SETTLE_S_DEFAULT
    }

    fn words(&self, key: &str) -> Result<Vec<String>, HostError> {
        match self.get(key) {
            Ok(serde_json::Value::Array(items)) => items
                .into_iter()
                .map(|item| match item {
                    serde_json::Value::String(word) => Ok(word),
                    other => Err(HostError::Unreadable(format!(
                        "setting {key} holds a non-string word ({other})"
                    ))),
                })
                .collect(),
            Ok(other) => Err(HostError::Unreadable(format!(
                "setting {key} is not a list (got {other})"
            ))),
            Err(why) => Err(HostError::Unreadable(format!("setting {key}: {why}"))),
        }
    }
}

/// How long a pane tail read for a seat's limit line is held in Orca's process screen cache (60 s).
pub const PANE_TAIL_TTL_DEFAULT_S: f64 = 60.0;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// A host call, a placement, or the hold/presence gate refused or could not read.
///
/// Same three-way split as [`crate::Error`]: a refusal is a deliberate no, an unreadable read is
/// UNKNOWN (never an empty answer), and a not-found names an absent pane or record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// The host refused the act, naming its own code/detail where it gave one.
    Refused { why: String, code: Option<String> },
    /// A read failed: the CLI is absent, its reply would not parse, a box could not be read.
    Unreadable(String),
    /// The thing is absent: no pane, no host, no record.
    NotFound(String),
}

impl HostError {
    /// A refusal that names its own code (`selector_not_found`, `terminal_handle_stale`, ...).
    pub fn refused(why: impl Into<String>) -> Self {
        HostError::Refused {
            why: why.into(),
            code: None,
        }
    }

    /// A refusal carrying the host's own error code.
    pub fn coded(why: impl Into<String>, code: impl Into<String>) -> Self {
        HostError::Refused {
            why: why.into(),
            code: Some(code.into()),
        }
    }

    /// An unreadable read (UNKNOWN, never empty).
    pub fn unreadable(why: impl Into<String>) -> Self {
        HostError::Unreadable(why.into())
    }

    /// An absence.
    pub fn not_found(what: impl Into<String>) -> Self {
        HostError::NotFound(what.into())
    }

    /// The host's own error code when it gave one.
    pub fn code(&self) -> Option<&str> {
        match self {
            HostError::Refused { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostError::Refused { why, code: Some(code) } => write!(f, "refused [{code}]: {why}"),
            HostError::Refused { why, code: None } => write!(f, "refused: {why}"),
            HostError::Unreadable(why) => write!(f, "unreadable: {why}"),
            HostError::NotFound(what) => write!(f, "not found: {what}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<HostError> for Error {
    fn from(err: HostError) -> Self {
        match err {
            HostError::Refused { why, .. } => Error::refused(why),
            HostError::Unreadable(why) => Error::unreadable(why),
            HostError::NotFound(what) => Error::not_found(what),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Pane rows and the draft read
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pane {
    /// The host's handle for the pane, unique within one list.
    pub handle: String,
    /// The pane's title, when the host names one.
    pub title: Option<String>,
    /// The tab title, when the host names one (Orca's tab bar).
    pub tab_title: Option<String>,
    /// The folder the pane is bound to, or `None` for an unbound pane.
    pub cwd: Option<String>,
    /// The pane holds a live agent.
    pub alive: bool,
    /// A terminal that runs on with no tab showing it (an orphan `reattach` puts back).
    pub orphaned: bool,
    /// A connected pane whose saved tab is not mounted but stands: alive and writable, never reattached.
    pub parked: bool,
    /// The pane's pty, an identity across a host restart.
    pub pty: Option<String>,
    /// The live pid leading the pty's session.
    pub leader: Option<i64>,
    /// The host itself says this pane holds no agent, a bare shell it restored.
    pub shell: bool,
    /// The CLI the host names in the pane (`claude`, `devin`).
    pub agent: Option<String>,
    /// The command in front in the pane, where the host names one (tmux's `pane_current_command`).
    pub command: Option<String>,
    /// Seconds since the pane last printed, when the host names a stamp: an age read on the host's clock as its list
    /// returned, for a reader's quiet thresholds. Never a cursor: a reader that re-bases it on its own clock read reads
    /// the stall between the two reads as output.
    pub last_output_s: Option<f64>,
    /// When the pane last printed (epoch seconds, as the host stamped it: Orca's `lastOutputAt`, tmux's
    /// `pane_activity`, a headless log's mtime). The pane's output cursor: two lists name the same stamp for a pane that
    /// did not print, however long either took.
    pub last_output_at: Option<f64>,
    /// The host's lasting name for the pane's place in the window, when it has one: Orca's `<tabId>:<leafId>`, which
    /// stays through a restart where the handle does not. A seat's record keeps it (`record::PANE_KEY`).
    pub pane_key: Option<String>,
}

/// One project (a repo or folder) a pane host keeps in its sidebar ([`PaneHost::projects`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Project {
    /// The host's own id for the project, the one its remove call takes.
    pub id: String,
    /// The folder the project names on its host.
    pub path: String,
    /// The name the host shows.
    pub name: String,
    /// The execution host the project lives on, when the host names one other than this box (an SSH or runtime
    /// project): its path is that host's, so this box's filesystem says nothing about it.
    pub remote: Option<String>,
}

impl Pane {
    /// A pane whose presence a send may act on: alive or parked (a parked tab is the seat's live pane).
    pub fn live(&self) -> bool {
        self.alive || self.parked
    }
}

/// Orca omits the draft field for an EMPTY composer, so "the host named no box" and "the box is
/// empty" are different facts and stay different here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftState {
    /// The host returned a composer string: `text` is it (possibly empty).
    String,
    /// The host named no composer field at all.
    Missing,
    /// The host named the field as JSON null.
    Null,
    /// The host named the field, but not as a string.
    NonString,
    Unknown,
}

impl DraftState {
    /// Is this draft's text the host's own string (so an empty text is a measured empty box)?
    pub fn is_string(self) -> bool {
        matches!(self, DraftState::String)
    }
}

/// A draft read: the composer text with its state, or the reason it could not be read.
pub type Draft = Result<(String, DraftState), HostError>;

// ---------------------------------------------------------------------------------------------
// The PaneHost trait
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Start {
    /// The seat's own working folder (the command enters it first when filed elsewhere).
    pub cwd: String,
    /// The host folder to file the pane under (`place`'s answer, else `None` for `cwd`).
    pub place: Option<String>,
    /// The display title the host sets on the pane and its tab.
    pub title: String,
    /// The command line the pane runs.
    pub line: String,
    /// The project's own pane folder: its word in `seats.pane_project_folders`, else the one it gets without a word
    /// ([`crate::identity::default_pane_folder`]).
    pub folder: Option<String>,
    /// The seat this start is for.
    pub seat: String,
    /// The pane the seat had, for a host that can start it there again (Orca). None starts it in a new one.
    pub had: Option<HadPane>,
}

/// The pane a seat had, and what a host must know before it starts the seat there again ([`Start::had`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HadPane {
    /// The pane's lasting name ([`Pane::pane_key`]), from the seat's record.
    pub key: String,
    /// The titles fleet gives this seat's panes: a dead tab carrying exactly one of them is one the seat left behind.
    pub titles: Vec<String>,
    /// The handles and the session leaders of the panes live harness processes run in. None of these is ever ended.
    pub held_handles: BTreeSet<String>,
    pub held_leaders: BTreeSet<i64>,
    /// The handle of the pane the seat's own last process ran in, once none of its processes runs: a program a host still
    /// names under it has ended.
    pub ended: Option<String>,
    /// The tab groups around that pane before its old process was stopped, for a seat fleet put in a group before: a new tab
    /// then goes where a hand had put the old one. None: not read.
    pub stood: Option<TabGroups>,
}

/// One group of tabs in a host's window ([`PaneHost::tab_groups`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabGroup {
    /// The host's name of it, good for one look: a group goes with its last tab.
    pub id: String,
    /// The lasting names of the panes in its tabs ([`Pane::pane_key`]).
    pub panes: Vec<String>,
}

/// The tab groups of one workspace of a host, left to right.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabGroups {
    /// The host's name of the workspace.
    pub worktree: String,
    pub groups: Vec<TabGroup>,
}

impl TabGroups {
    /// The group the tab of pane `key` stands in.
    pub fn of(&self, key: &str) -> Option<&TabGroup> {
        self.groups.iter().find(|g| g.panes.iter().any(|p| tab_of(p) == tab_of(key)))
    }
}

/// The tab of a pane's lasting name `<tab>:<leaf>`.
pub fn tab_of(pane_key: &str) -> &str {
    pane_key.split(':').next().unwrap_or_default()
}

/// Where a tab goes ([`PaneHost::move_tab`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupMove {
    /// Into the group of this id.
    Into(String),
    /// Into a new group beside the one of this id.
    Beside { group: String, left: bool },
}

/// What ending a pane's process for a seat that starts again came to ([`PaneHost::stop_in_place`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// The process has ended and its tab stands.
    InPlace,
    /// The process was told to end and has not inside the wait. Its tab stands.
    NotYet,
    /// The pane is closed; and why its tab could not be kept, when the host says.
    Closed(String),
}

/// Where the last start put a seat ([`PaneHost::landed`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Landed {
    /// The lasting name of the pane it runs in, when the host has one ([`Pane::pane_key`]).
    pub pane_key: Option<String>,
    /// What the start's answer says of it: that the seat is back in its old tab. None for a new tab.
    pub said: Option<String>,
}

/// Maximum wall time [`PaneHost::tail_readable`] waits for a newly fitted pane to redraw before giving up for now.
pub const READABLE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A pane's screen read by an act that must read what the pane shows it ([`PaneHost::tail_readable`]).
pub struct Readable {
    pub screen: String,
    /// What was done to make it readable, in words; None when nothing was.
    pub fitted: Option<String>,
    /// Why it still is too narrow to read: `screen` may break any word at the pane's edge. None when it reads.
    pub narrow: Option<String>,
}

impl Readable {
    /// `screen` as it was read, nothing done.
    pub fn as_is(screen: String) -> Self {
        Readable { screen, fitted: None, narrow: None }
    }
}

/// One agent its pane host says waits on a person ([`PaneHost::waiting`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Waiting {
    /// The question, or what permission is asked, in the host's words.
    pub words: String,
    /// When the host says the wait began, epoch seconds.
    pub since: f64,
}

/// THE HOST CHOICE IS CONFIGURATION, NOT A MATCH. A caller names a host by a string from
/// `seats.pane_host` and [`host_of`] builds it; a fourth host is a new `impl PaneHost` registered in
/// [`registry`], never an edit to a match arm inside a verb.
pub trait PaneHost {
    /// The adapter's name (`orca`, `tmux`, `headless`), the string a setting or `pane_host` names it by.
    fn name(&self) -> &str;

    /// This box can reach the host (its program is installed). Only looks; never starts the host.
    fn present(&self) -> bool;

    /// Every pane the host holds, at most `timeout` seconds when given.
    fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError>;

    /// The session leader for one custody candidate. A host that needs a separate probe must
    /// tie its reply to this pane and prove a live foreground seat process via `owns(pid, session)`.
    fn custody_leader(&self, pane: &Pane, _owns: &dyn Fn(i32, i32) -> bool) -> Result<Option<i64>, HostError> {
        Ok(pane.leader)
    }

    /// Start a pane, returning its handle.
    fn start(&self, start: &Start) -> Result<String, HostError>;

    /// [`PaneHost::start`] for a line whose program takes `said` as its first turn on its argv: words fleet puts into the
    /// session with no key typed, so [`Typing`] writes them to the typed record as it writes a send.
    fn start_saying(&self, start: &Start, said: Option<&str>) -> Result<String, HostError> {
        let mut prompts = Vec::new();
        if let Some(s) = said { prompts.push(s); }
        self.start_saying_all(start, &prompts)
    }

    /// [`PaneHost::start_saying`] when one launch hands the program more than one prompt on argv (e.g. `order_second`'s
    /// `BEFORE_ORDER` followed by the helper order).
    fn start_saying_all(&self, start: &Start, said: &[&str]) -> Result<String, HostError> {
        let _ = said;
        self.start(start)
    }

    /// The pane's last `lines` lines, read now: the read an act decides on (a dialog it answers, a screen it waits on).
    fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError>;

    /// The pane's last `lines` lines for a look that types nothing (a tick's sensor, a walk's wall line): a host whose
    /// screen read is costly answers from a read up to [`PANE_TAIL_TTL_DEFAULT_S`] (60 s) old that any caller in this process made
    /// ([`orca::Orca`]'s screen cache); a host whose read is cheap reads now. A write into the pane drops its held screen.
    fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        self.tail(handle, lines)
    }

    /// [`PaneHost::tail`] for an act that must read what the pane will show it (a CLI's own question): a pane drawn too
    /// narrow to read is given a readable grid first, and read again. A host that knows no pane's width reads it as it is.
    fn tail_readable(&self, handle: &str, lines: usize) -> Result<Readable, HostError> {
        self.tail(handle, lines).map(Readable::as_is)
    }

    /// [`PaneHost::tail_readable`], waiting at most `wait` for a newly fitted pane to redraw. A zero wait still fits a
    /// narrow pane so the next look reads it wide without stalling this pass.
    fn tail_readable_within(&self, handle: &str, lines: usize, wait: std::time::Duration) -> Result<Readable, HostError> {
        let _ = wait;
        self.tail_readable(handle, lines)
    }

    /// The refusal a send would meet now at its CLI's own question (a `seats.blocking_prompts` row). Only [`Typing`] holds the table.
    fn at_question(&self, handle: &str) -> Option<HostError> {
        let _ = handle;
        None
    }

    /// The pane's screen and the text its input box holds, as ONE look: a send that rests on both never joins two moments.
    fn look(&self, handle: &str, lines: usize) -> Result<(String, Draft), HostError> {
        let screen = self.tail(handle, lines)?;
        Ok((screen, self.draft(handle).unwrap_or_else(|| Err(HostError::unreadable("no draft slot")))))
    }

    /// Type `text` into the pane, then Enter unless `enter` is false.
    ///
    /// A plain adapter writes the keys the caller gave it. Every fleet caller reaches a pane through
    /// the gated facade ([`Gated`]), which reads the box first; `send` is the host's raw keystroke.
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError>;

    /// Take back fleet's own key (a backspace): nothing is asked first, the key it takes back already went in.
    fn take_back(&self, handle: &str, keys: &str) -> Result<(), HostError> {
        self.send(handle, keys, false)
    }

    /// Put a person's own words back into the box fleet lifted them out of ([`leftwords`]), without an Enter. They stay theirs: no
    /// record says fleet typed them, so the Enter a person gives them later sends that person's words.
    fn put_back(&self, handle: &str, words: &str) -> Result<(), HostError> {
        self.send(handle, words, false)
    }

    /// Whether fleet's own record says it typed `key` into the pane and never took it back. A host with no record: false.
    fn key_stands(&self, _handle: &str, _key: &str) -> bool {
        false
    }

    /// Whether the host's own record proves the listed `pane` is still the process it started (its pid and birth). A
    /// handle, a label or a title is no such proof: each can pass to another program.
    fn vouches(&self, _pane: &Pane) -> bool {
        false
    }

    /// Close the very `pane` that was listed and proven, by its leader. A host whose handles pass to other panes closes
    /// nothing when another process leads it by now, and leaves what else stands under that name.
    fn close_proven(&self, pane: &Pane) -> Result<(), HostError> {
        self.stop(&pane.handle)
    }

    /// Close the pane.
    fn stop(&self, handle: &str) -> Result<(), HostError>;

    /// End the pane's process for a seat that starts again, and keep its tab where the host can, so the seat comes back in
    /// the same place. It waits at most `within_s` for the process to end. A host that cannot keep the tab closes the pane.
    fn stop_in_place(&self, handle: &str, _within_s: f64) -> Result<Stopped, HostError> {
        self.stop(handle).map(|()| Stopped::Closed(String::new()))
    }

    /// A stop after `custody_leader`. Hosts that signal a foreground job rather than the
    /// pane itself can recheck its identity immediately before each signal.
    fn stop_owned(&self, pane: &Pane, within_s: f64, _owns: &dyn Fn(i32, i32) -> bool) -> Result<Stopped, HostError> {
        self.stop_in_place(&pane.handle, within_s)
    }

    /// Close the dead tabs a seat left beside its pane `used` (its lasting key): whole tabs with no process, titled
    /// exactly as one of `titles`. `used` is its live pane, or with `ended` the dead one a closed seat was last in, which
    /// closes too. What was done, in words; empty when nothing was. A host without such tabs does nothing.
    fn close_dead_tabs(&self, _titles: &[String], _used: &str, _ended: bool) -> String {
        String::new()
    }

    /// Give a running pane whose screen reads too narrow to read a readable grid (optional).
    /// What was done or stood in the way, in words; empty when that is what the look before it said.
    fn fit_pane(&self, _handle: &str) -> String {
        String::new()
    }

    /// The text in the pane's input box, with its [`DraftState`] (optional: a host with no box read
    /// answers `None`). A host that cannot read the box answers `Err`, never an empty `Ok`.
    fn draft(&self, _handle: &str) -> Option<Draft> {
        None
    }

    /// This is NOT [`Pane::parked`], the display list's boolean projection: a status read,
    /// never proof enough to relax a safety gate. Only a host with a raw saved-tab query overrides
    /// this; every other host answers `None`, and a caller treats `None` as "not proven".
    fn parked(&self, _handle: &str) -> Option<bool> {
        None
    }

    fn reads_composer(&self) -> bool {
        true
    }

    /// Whether a long line, or one with a `!` in it, goes into the pane as one paste. OpenCode 2.5.1 takes keys that
    /// come in one burst for a command of the shell as soon as one of them is a `!`, wherever it stands, and runs the
    /// whole line.
    fn pastes(&self, _handle: &str) -> Result<bool, HostError> {
        Ok(false)
    }

    fn conditional_send(&self) -> bool {
        false
    }

    fn send_fold_input(
        &self,
        _pane: &str,
        _leader: i64,
        _expected: &str,
        _text: &str,
        _enter: bool,
    ) -> Result<bool, HostError> {
        Err(HostError::refused(format!(
            "{}: send_fold_input is not a slot this host has",
            self.name()
        )))
    }

    /// Whether the line just typed into `handle` with its Enter left the pane's input box ([`submitted`]): `Some(true)`
    /// when the box no longer holds it, `Some(false)` when it still does after the extra Enters `seats.submit_enters`
    /// allows, `None` when no box was read. A plain adapter reads nothing and answers `None`; [`Typing`], the wrapper
    /// [`host_of`] puts on every adapter, reads the screen, types the extra Enter and writes the verdict to the typed record.
    /// Its own `send` and `send_fold_input` ask it after every line sent with Enter; a caller that types the Enter as a
    /// key of its own ([`probed_send`]) asks it after that key.
    fn confirm_submitted(&self, _handle: &str, _text: &str) -> Option<bool> {
        None
    }

    /// Type `keys` that ANSWER the CLI's own question on the screen: a `seats.blocking_prompts` row's, or the one key a
    /// person names (`fleet seat key`). Every other send into a pane at such a question is refused ([`Typing`]).
    fn answer(&self, handle: &str, keys: &str) -> Result<(), HostError> {
        self.send(handle, keys, false)
    }

    /// Type `text` with its Enter and answer the host's own receipt of it: `Some(true)` when the host saw the line start a
    /// turn, `Some(false)` when its receipt names no turn start (a busy pane queues the line, a swallowed Enter left it), `None`
    /// when the host gives no receipt. A plain adapter sends and answers `None`; Orca asks `--wait-submit`
    /// (`seats.orca_wait_submit_s`). [`Typing`] takes a `Some(true)` as the proof and reads the screen only without one.
    fn send_submit(&self, handle: &str, text: &str) -> Result<Option<bool>, HostError> {
        self.send(handle, text, true).map(|()| None)
    }

    fn queued_send_hint(&self, _handle: &str) -> Option<String> {
        None
    }

    /// The folder a new pane is filed under, or `None` for `start.cwd` (optional).
    ///
    /// A replace asks it BEFORE stopping the old pane; a host that cannot create the pane refuses.
    fn place(
        &self,
        _start: &Start,
        _prior: Option<&str>,
        _recorded: Option<&str>,
    ) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    /// Put an orphaned terminal back in a tab, leaving its process running (optional).
    fn reattach(&self, _handle: &str) -> Result<(), HostError> {
        Err(HostError::refused(format!(
            "{}: reattach is not a slot this host has",
            self.name()
        )))
    }

    /// Set the pane's display title (optional).
    fn title(&self, _handle: &str, _label: &str) -> Result<(), HostError> {
        Err(HostError::refused(format!(
            "{}: title is not a slot this host has",
            self.name()
        )))
    }

    fn mount_of(&self, _handle: &str) -> Option<String> { None }

    /// Where the last `start` put `handle`.
    fn landed(&self, _handle: &str) -> Landed { Landed::default() }

    /// The tab groups of the workspace the pane of this lasting name stands in. None: a host with no groups, or none that shows it.
    fn tab_groups(&self, _pane_key: &str) -> Result<Option<TabGroups>, HostError> { Ok(None) }

    /// Put that pane's tab, which stands in `_from`, into another group: the groups once the host shows it there.
    fn move_tab(&self, _pane_key: &str, _from: &TabGroups, _to: &GroupMove) -> Result<TabGroups, HostError> {
        Err(HostError::refused(format!("{}: move_tab is not a slot this host has", self.name())))
    }

    /// Replace a seat's pane in place (optional): close the captured handle after proving its identity,
    /// confirm fresh absence, then start the replacement. Raises without starting a second pane when
    /// identity changed or inventory is unreadable.
    fn replace(&self, _handle: &str, _start: &Start) -> Result<String, HostError> {
        Err(HostError::refused(format!(
            "{}: replace is not a slot this host has",
            self.name()
        )))
    }

    /// Fresh, complete `(handle, cwd)` inventory for removal custody (optional). Distinct from `list`:
    /// no display projection, no skipped rows, a live pane that names no folder is a refusal.
    fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
        Err(HostError::refused(format!(
            "{}: worktree_inventory is not a slot this host has",
            self.name()
        )))
    }

    fn rate_limits(&self, _timeout: Option<f64>, _refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
        None
    }

    fn kept_copies(&self, _user_home: &std::path::Path) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// The fleet plugin a Claude seat's start loads so the host's window shows the seat's program, state and helpers, by its
    /// name under `plugins/` (optional: None is a host that shows none, or one whose own part is not in `user_home`).
    fn status_plugin(&self, _user_home: &std::path::Path) -> Option<&'static str> {
        None
    }

    /// Every pane whose agent the host itself says waits on a person, by handle, in one call (optional: `None` is a host
    /// that cannot say). An `Err` is no answer, never "none waits".
    fn waiting(&self) -> Option<Result<BTreeMap<String, Waiting>, HostError>> {
        None
    }

    /// The note the host's window shows under the workspace at `folder` (optional: `None` is a host that shows none;
    /// `Ok(None)` is one with no workspace there). Asked under a short limit, never by starting a program.
    fn workspace_note(&self, _folder: &str) -> Option<Result<Option<String>, HostError>> {
        None
    }

    /// Put `note` there; an empty one takes it away (optional).
    fn set_workspace_note(&self, _folder: &str, _note: &str) -> Result<(), HostError> {
        Err(HostError::refused(format!("{}: set_workspace_note is not a slot this host has", self.name())))
    }

    /// Every project the host keeps in its sidebar, read fresh (optional: `None` is a host that keeps none, which a
    /// caller skips). A reply with no complete project array is an error, never an empty list.
    fn projects(&self) -> Option<Result<Vec<Project>, HostError>> {
        None
    }

    /// Remove one project from the host by its id, through the call the host's own Remove button makes (optional).
    /// The folder on disk is never touched; only the host's entry goes.
    fn remove_project(&self, _id: &str) -> Result<(), HostError> {
        Err(HostError::refused(format!(
            "{}: remove_project is not a slot this host has",
            self.name()
        )))
    }
}

// ---------------------------------------------------------------------------------------------
// The registry: the host choice is configuration
// ---------------------------------------------------------------------------------------------

/// A host adapter's constructor: `(settings, node) -> host`. `node` is the ssh alias a
/// `tmux@node-a` name reaches, or `None` for this box.
pub type Build = fn(&dyn Settings, Option<&str>) -> Result<Box<dyn PaneHost>, HostError>;

/// The registered adapters by name. A fourth host registers a constructor here; no verb matches on a
/// host's name, so a new adapter is never an edit to a `match`.
///
/// Returned once and rebuilt on demand: a caller ([`host_of`]) resolves by name and builds only the
/// one host it was configured to use.
pub fn registry() -> BTreeMap<&'static str, Build> {
    let mut map: BTreeMap<&'static str, Build> = BTreeMap::new();
    map.insert("orca", |settings, node| {
        if node.is_some() {
            return Err(HostError::refused(
                "orca reaches no node's panes (only an adapter with NODE_REACH does)",
            ));
        }
        Ok(Box::new(orca::Orca::new(settings)?))
    });
    map.insert("tmux", |settings, node| Ok(Box::new(tmux::Tmux::new(settings, node)?)));
    map.insert("headless", |settings, node| {
        if node.is_some() {
            return Err(HostError::refused(
                "headless reaches no node's panes (only an adapter with NODE_REACH does)",
            ));
        }
        Ok(Box::new(headless::Headless::new(settings)?))
    });
    map.insert("herdr", |settings, node| {
        if node.is_some() {
            return Err(HostError::refused(
                "herdr reaches no node's panes (only an adapter with NODE_REACH does)",
            ));
        }
        Ok(Box::new(herdr::Herdr::new(settings)?))
    });
    map
}

pub const AUTO_HOST: &str = "auto";
/// Windowed pane hosts probed in priority order when `seats.pane_host` is `"auto"`.
pub const AUTO_WINDOW_HOSTS: [&str; 3] = ["orca", "herdr", "tmux"];

/// Resolve `"auto"` by probing each windowed adapter's `present()` in [`AUTO_WINDOW_HOSTS`] order,
/// falling back to `"headless"` when none is installed on this box.
pub fn auto_pick(settings: &dyn Settings) -> Result<DetectedHost, HostError> {
    for candidate in AUTO_WINDOW_HOSTS {
        if let Ok(host) = host_of(settings, candidate) {
            if host.present() {
                return Ok((candidate.to_owned(), host));
            }
        }
    }
    let headless = host_of(settings, "headless")?;
    Ok(("headless".to_owned(), headless))
}

/// Build the host a setting or a record's `pane_host` names.
pub fn host_of(settings: &dyn Settings, name: &str) -> Result<Box<dyn PaneHost>, HostError> {
    if name.trim() == AUTO_HOST {
        return auto_pick(settings).map(|(_, host)| host);
    }
    let (adapter, node) = split(name);
    if !valid_name(adapter) {
        return Err(HostError::not_found(format!("no pane host named {name:?}")));
    }
    let build = registry().remove(adapter).ok_or_else(|| {
        HostError::not_found(format!(
            "no pane host named {adapter:?} (registered: orca, tmux, headless, herdr)"
        ))
    })?;
    let built = build(settings, node)?;
    Ok(match settings.typed_record() {
        Some(global) => Box::new(Typing::over(built, global, settings)),
        None => built,
    })
}

/// A settings MAP as a [`Settings`] reader, for a caller that holds the resolved map and no reader of
/// its own. A key the map holds none of answers unread, never a default invented here.
pub struct MapSettings<'a>(pub &'a BTreeMap<String, serde_json::Value>);

impl Settings for MapSettings<'_> {
    fn get(&self, key: &str) -> Result<serde_json::Value, String> {
        self.0.get(key).cloned().ok_or_else(|| format!("{key}: no setting names it"))
    }
}

/// The pane host [`host_of`] builds for the `seats.pane_host` the `settings` MAP names, as [`host_of`] hands it back. A map that names
/// no host, or one whose keys do not build, is `Err`: the caller keeps its own protection, never a
/// default host.
///
/// [`host_of`] itself takes a [`Settings`] reader; this is the one place a caller holding only the
/// resolved MAP is asked for a host. Each call builds a fresh adapter and holds no registry of its own:
/// the adapters cache per process where they hold (the runtime capabilities, [`PaneHost::parked`]'s
/// fresh read), so a caller that asks often keeps the answer itself, per call.
pub fn shared_for(settings: &BTreeMap<String, serde_json::Value>) -> Result<Option<Box<dyn PaneHost>>, HostError> {
    let map = MapSettings(settings);
    match map.text("seats.pane_host") {
        Err(HostError::Unreadable(why)) => Err(HostError::unreadable(why)),
        Err(other) => Err(other),
        Ok(name) => host_of(&map, &name).map(Some),
    }
}

/// The caller's environment word that names the adapter in effect, or turns it off (`none`, `off`).
pub const METAHARNESS_ENV: &str = "FLEET_METAHARNESS";

pub fn detect_for(settings: &dyn Settings, word: &str) -> Result<Option<DetectedHost>, &'static str> {
    let word = word.trim().to_ascii_lowercase();
    if turned_off(&word) { return Ok(None); }
    let name = if word.is_empty() { settings.text("seats.pane_host").map_err(|_| "cli.run.harness.setting")? } else { word };
    if name.trim() == AUTO_HOST {
        return auto_pick(settings).map(Some).map_err(|_| "cli.run.harness.host");
    }
    if name.contains('@') { return Err("cli.run.harness.remote_host"); }
    match host_of(settings, &name) {
        Ok(built) => Ok(built.present().then_some((name, built))),
        Err(HostError::NotFound(_)) => Ok(None),
        Err(_) => Err("cli.run.harness.host"),
    }
}

fn turned_off(word: &str) -> bool { matches!(word.trim().to_ascii_lowercase().as_str(), "none" | "off") }

#[derive(Debug, Default)]
pub struct PaneCensus(Vec<(String, std::path::PathBuf)>);

fn real(path: &str) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(crate::pytext::normpath(path)))
}

impl PaneCensus {
    /// The panes of `found` ([`detect_for`] under `word`). "Could not look" is an Err, never an empty census, since an empty
    /// one lets a room be deleted; only a word that turns the metaharness off answers empty with no host.
    pub fn read(found: Option<DetectedHost>, word: &str) -> Result<PaneCensus, String> {
        let Some((_name, host)) = found else {
            return if turned_off(word) {
                Ok(PaneCensus::default())
            } else {
                Err("metaharness CLI identity unavailable; pane inventory UNKNOWN (install orca-ide, herdr, or tmux, or set seats.pane_host)".to_owned())
            };
        };
        let mut rows = Vec::new();
        for (handle, cwd) in host.worktree_inventory().map_err(|why| format!("metaharness pane list unavailable: {why}"))? {
            let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { continue };
            if !cwd.starts_with('/') { return Err(format!("metaharness pane list unavailable: pane {handle} names no absolute folder ({cwd:?})")); }
            rows.push((if handle.is_empty() { "?".to_owned() } else { handle }, real(&cwd)));
        }
        Ok(PaneCensus(rows))
    }

    /// With each seat's home beside the panes: a seat whose program is down has no pane and no process in its checkout, and
    /// the home is still where it starts again. `homes` are (seat, folder); a seat that names no folder has none.
    pub fn with_homes(mut self, homes: impl IntoIterator<Item = (String, String)>) -> PaneCensus {
        self.0.extend(homes.into_iter().filter(|(_, at)| at.starts_with('/')).map(|(seat, at)| (format!("the home of seat {seat}"), real(&at))));
        self
    }

    /// The panes bound to `room` or below it, and the seats whose home it holds.
    pub fn at(&self, room: &std::path::Path) -> Vec<String> {
        let want = real(&room.to_string_lossy());
        self.0.iter().filter(|(_, at)| at.starts_with(&want)).map(|(handle, _)| handle.clone()).collect()
    }
}

pub struct Typing {
    inner: Box<dyn PaneHost>,
    global: std::path::PathBuf,
    submit: Submit,
    questions: Vec<crate::cliprompt::Prompt>,
    ledger: fleetd_infra::panetyped::Cap,
}

impl Typing {
    /// `inner` as [`host_of`] wraps every adapter it builds, under `settings`.
    pub(crate) fn over(inner: Box<dyn PaneHost>, global: std::path::PathBuf, settings: &dyn Settings) -> Typing {
        // The typed record's bound (gate-2 memory): 4 MiB byte cap, 512-line floor.
        let ledger = fleetd_infra::panetyped::Cap {
            max_bytes: fleetd_infra::panetyped::DEFAULT_MAX_BYTES,
            min_lines: fleetd_infra::panetyped::MIN_LINES,
        };
        let mut questions = crate::cliprompt::guarding(settings);
        if questions.is_empty() {
            questions = crate::cliprompt::no_key_prompts();
        }
        Typing { inner, global, submit: Submit::from_settings(settings), questions, ledger }
    }

    /// Refuse a send while the pane's screen, read now, waits on its CLI's own question (or a no-key limit page).
    fn unasked(&self, handle: &str) -> Result<(), HostError> { self.unasked_by(handle, false) }

    /// [`Typing::unasked`], and with `enter` while Claude Code's box takes a command for the shell. Every other program's box says
    /// that to whoever reads it first ([`SHELL_SIGN`]); Claude Code's is not read by all who type.
    fn unasked_by(&self, handle: &str, enter: bool) -> Result<(), HostError> {
        if self.questions.is_empty() {
            return Ok(());
        }
        let screen = self.tail(handle, SUBMIT_TAIL_LINES).ok();
        if enter && screen.as_deref().is_some_and(claude_in_shell) { return Err(HostError::refused(IN_SHELL_MODE)); }
        match screen.as_deref().and_then(|screen| crate::cliprompt::asking(screen, &self.questions)) {
            Some(prompt) => Err(HostError::coded(crate::cliprompt::unsent(prompt), crate::cliprompt::ASKING)),
            None => Ok(()),
        }
    }

    /// [`whole_page`] of a readable screen. One that stays narrow decides nothing, so it is read no second time.
    fn whole(&self, handle: &str, read: Readable) -> Readable {
        if read.narrow.is_some() { return read; }
        Readable { screen: whole_page(read.screen, |all| self.inner.tail(handle, all)), ..read }
    }

    fn typed(&self, via: &str, to: &str, text: &str) {
        fleetd_infra::panetyped::record_quietly(&self.global, &format!("{}/{via}", self.inner.name()), Some(to), text, self.ledger);
    }

    /// What a line typed with its Enter came to, and which proof decided it: the host's own receipt of a turn start
    /// (`receipt`, Orca's `--wait-submit`) first; without one, the screen ([`submitted`]: the box read, one more Enter while it
    /// still holds the line). The verdict and its proof are the typed record's second row.
    fn confirm(&self, handle: &str, text: &str, receipt: Option<bool>) -> Option<bool> {
        let (verdict, enters, proof) = if receipt == Some(true) {
            (Some(true), 0, Some("receipt"))
        } else {
            let (verdict, enters) = submitted(&*self.inner, handle, text, self.submit, &self.questions, &mut sleep_short);
            (verdict, enters, verdict.map(|_| "screen"))
        };
        let via = format!("{}/submit", self.inner.name());
        fleetd_infra::panetyped::record_submitted_quietly(&self.global, &via, Some(handle), text, fleetd_infra::panetyped::Submitted { submitted: verdict, enters, proof }, self.ledger);
        if verdict == Some(false) {
            eprintln!("fleet: a line typed into pane {handle} still sits in its input box after {} Enter(s): typed, never submitted", enters + 1);
        }
        verdict
    }
}

impl PaneHost for Typing {
    fn name(&self) -> &str { self.inner.name() }
    fn present(&self) -> bool { self.inner.present() }
    fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> { self.inner.list(timeout) }
    fn custody_leader(&self, pane: &Pane, owns: &dyn Fn(i32, i32) -> bool) -> Result<Option<i64>, HostError> {
        self.inner.custody_leader(pane, owns)
    }
    fn start(&self, start: &Start) -> Result<String, HostError> { self.inner.start(start) }
    /// The harness stamps a first turn on its argv as typed by a person.
    fn start_saying_all(&self, start: &Start, said: &[&str]) -> Result<String, HostError> {
        let via = format!("{}/start", self.inner.name());
        for text in said {
            fleetd_infra::panetyped::record_quietly(&self.global, &via, None, text, self.ledger);
        }
        self.inner.start(start)
    }
    /// More than `lines` only when they start inside the page they end in ([`whole_page`]).
    fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        self.inner.tail(handle, lines).map(|screen| whole_page(screen, |all| self.inner.tail(handle, all)))
    }
    fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        self.inner.tail_held(handle, lines).map(|screen| whole_page(screen, |all| self.inner.tail_held(handle, all)))
    }
    fn tail_readable(&self, handle: &str, lines: usize) -> Result<Readable, HostError> {
        self.inner.tail_readable(handle, lines).map(|read| self.whole(handle, read))
    }
    fn tail_readable_within(&self, handle: &str, lines: usize, wait: std::time::Duration) -> Result<Readable, HostError> {
        self.inner.tail_readable_within(handle, lines, wait).map(|read| self.whole(handle, read))
    }
    fn answer(&self, handle: &str, keys: &str) -> Result<(), HostError> {
        if let Some(page) = self.tail(handle, SUBMIT_TAIL_LINES).ok().as_deref().and_then(crate::cliprompt::no_key_page) {
            let prompt = crate::cliprompt::Prompt { text: page.to_owned(), answer: None, spelled: String::new() };
            return Err(HostError::coded(crate::cliprompt::unsent(&prompt), crate::cliprompt::ASKING));
        }
        self.typed("answer", handle, keys);
        self.inner.send(handle, keys, false)
    }
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        self.unasked_by(handle, enter)?;
        self.typed("send", handle, text);
        // A long slash command would reach Claude Code as a paste, which is no command ([`pieces`]).
        if enter && pieces::wanted(self, handle, text)? {
            pieces::send(self.inner.as_ref(), handle, text, &|| self.unasked_by(handle, true))?;
            self.confirm_submitted(handle, text);
            return Ok(());
        }
        if !enter || self.submit.settle_s <= 0.0 || text.trim().is_empty() {
            return self.inner.send(handle, text, enter);
        }
        let receipt = self.inner.send_submit(handle, text)?;
        self.confirm(handle, text, receipt);
        Ok(())
    }
    fn look(&self, handle: &str, lines: usize) -> Result<(String, Draft), HostError> { self.inner.look(handle, lines) }
    fn at_question(&self, handle: &str) -> Option<HostError> { self.unasked(handle).err() }
    fn take_back(&self, handle: &str, keys: &str) -> Result<(), HostError> {
        // Recorded once it went in: a backspace that failed leaves the key standing in the record too ([`PaneHost::key_stands`]).
        self.inner.take_back(handle, keys)?;
        self.typed("take_back", handle, keys);
        Ok(())
    }
    fn put_back(&self, handle: &str, words: &str) -> Result<(), HostError> {
        self.unasked(handle)?;
        self.inner.put_back(handle, words)
    }
    fn key_stands(&self, handle: &str, key: &str) -> bool {
        fleetd_infra::panetyped::key_stands(&self.global, handle, key)
    }
    fn confirm_submitted(&self, handle: &str, text: &str) -> Option<bool> {
        if self.submit.settle_s <= 0.0 || text.trim().is_empty() {
            return None;
        }
        self.confirm(handle, text, None)
    }
    fn vouches(&self, pane: &Pane) -> bool { self.inner.vouches(pane) }
    fn close_proven(&self, pane: &Pane) -> Result<(), HostError> { self.inner.close_proven(pane) }
    fn stop(&self, handle: &str) -> Result<(), HostError> { self.inner.stop(handle) }
    fn stop_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, HostError> { self.inner.stop_in_place(handle, within_s) }
    fn stop_owned(&self, pane: &Pane, within_s: f64, owns: &dyn Fn(i32, i32) -> bool) -> Result<Stopped, HostError> {
        self.inner.stop_owned(pane, within_s, owns)
    }
    fn close_dead_tabs(&self, titles: &[String], used: &str, ended: bool) -> String { self.inner.close_dead_tabs(titles, used, ended) }
    fn fit_pane(&self, handle: &str) -> String { self.inner.fit_pane(handle) }
    fn draft(&self, handle: &str) -> Option<Draft> { self.inner.draft(handle) }
    fn parked(&self, handle: &str) -> Option<bool> { self.inner.parked(handle) }
    fn reads_composer(&self) -> bool { self.inner.reads_composer() }
    fn pastes(&self, handle: &str) -> Result<bool, HostError> { self.inner.pastes(handle) }
    fn conditional_send(&self) -> bool { self.inner.conditional_send() }
    fn send_fold_input(&self, pane: &str, leader: i64, expected: &str, text: &str, enter: bool) -> Result<bool, HostError> {
        self.unasked(pane)?;
        self.typed("send_fold_input", pane, text);
        let sent = self.inner.send_fold_input(pane, leader, expected, text, enter)?;
        if sent && enter {
            self.confirm_submitted(pane, text);
        }
        Ok(sent)
    }
    fn queued_send_hint(&self, handle: &str) -> Option<String> { self.inner.queued_send_hint(handle) }
    fn place(&self, start: &Start, prior: Option<&str>, recorded: Option<&str>) -> Result<Option<String>, HostError> {
        self.inner.place(start, prior, recorded)
    }
    fn reattach(&self, handle: &str) -> Result<(), HostError> { self.inner.reattach(handle) }
    fn title(&self, handle: &str, label: &str) -> Result<(), HostError> { self.inner.title(handle, label) }
    fn mount_of(&self, handle: &str) -> Option<String> { self.inner.mount_of(handle) }
    fn landed(&self, handle: &str) -> Landed { self.inner.landed(handle) }
    fn tab_groups(&self, pane_key: &str) -> Result<Option<TabGroups>, HostError> { self.inner.tab_groups(pane_key) }
    fn move_tab(&self, pane_key: &str, from: &TabGroups, to: &GroupMove) -> Result<TabGroups, HostError> { self.inner.move_tab(pane_key, from, to) }
    fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> { self.inner.replace(handle, start) }
    fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> { self.inner.worktree_inventory() }
    fn rate_limits(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
        self.inner.rate_limits(timeout, refresh)
    }
    fn kept_copies(&self, user_home: &std::path::Path) -> Vec<std::path::PathBuf> { self.inner.kept_copies(user_home) }
    fn status_plugin(&self, user_home: &std::path::Path) -> Option<&'static str> { self.inner.status_plugin(user_home) }
    fn waiting(&self) -> Option<Result<BTreeMap<String, Waiting>, HostError>> { self.inner.waiting() }
    fn workspace_note(&self, folder: &str) -> Option<Result<Option<String>, HostError>> { self.inner.workspace_note(folder) }
    fn set_workspace_note(&self, folder: &str, note: &str) -> Result<(), HostError> { self.inner.set_workspace_note(folder, note) }
    fn projects(&self) -> Option<Result<Vec<Project>, HostError>> { self.inner.projects() }
    fn remove_project(&self, id: &str) -> Result<(), HostError> { self.inner.remove_project(id) }
}

/// How a typed line is confirmed submitted ([`submitted`]): `settle_s` (default 1 s) is how long after its
/// Enter the screen is read, and again after each extra Enter; `enters` (default 1) is how many extra Enters
/// a line that still sits in the box is given. A `settle_s` of 0 confirms nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Submit {
    pub settle_s: f64,
    pub enters: u32,
}

/// Default submit-confirmation settle seconds and extra Enters.
pub const SUBMIT_SETTLE_S_DEFAULT: f64 = 1.0;
const SUBMIT_ENTERS_DEFAULT: u32 = 1;
/// The screen rows read for the input box: a box holding a 1400-character line wraps to about 15 rows, and the footer
/// under it (model, mode, background tasks) is up to about 10 more.
pub(crate) const SUBMIT_TAIL_LINES: usize = 60;
/// More lines than a pane draws: the whole of its screen.
const WHOLE_SCREEN_LINES: usize = 1000;

/// `screen`, or the whole screen read once more when a CLI's page was cut above its menu
/// ([`crate::cliprompt::cut`]): the page's question stands over a list as long as what the seat runs.
fn whole_page(screen: String, read: impl FnOnce(usize) -> Result<String, HostError>) -> String {
    if crate::cliprompt::cut(&screen) { read(WHOLE_SCREEN_LINES).unwrap_or(screen) } else { screen }
}
/// How many of the box's first non-blank characters must stand in the typed line for the box to read as holding it.
const SUBMIT_HEAD_CHARS: usize = 32;

impl Submit {
    /// The bounds from settings; out-of-range values are clamped into `[0, 30]`.
    pub fn from_settings(settings: &dyn Settings) -> Self {
        let s = settings.submit_settle_s();
        let settle_s = if s.is_finite() { s.clamp(0.0, 30.0) } else { SUBMIT_SETTLE_S_DEFAULT };
        Submit { settle_s, enters: SUBMIT_ENTERS_DEFAULT }
    }
}

/// Claude Code's input box on `screen`: the rows from a `❯` row under a rule down to the next rule, the glyph dropped. A named
/// session, every fleet seat, has its name written into the rule over the box.
fn claude_box(screen: &str) -> Option<String> {
    claude_box_over(screen, CLAUDE_PROMPT).map(|(held, _)| held)
}

const CLAUDE_PROMPT: char = '\u{276f}';

/// What a program's box begins with while it takes a command for the shell: the key that puts it there.
pub(crate) const SHELL_SIGN: &str = "!";

/// Why no line goes into such a box.
pub const IN_SHELL_MODE: &str = "its input line takes a command for the shell now, so a line sent there would run as one";

/// Whether Claude Code's box on `screen` takes a command for the shell (2.1.358): `!` stands where its prompt sign stood.
fn claude_in_shell(screen: &str) -> bool {
    claude_box_over(screen, '!').is_some_and(|(_, under)| only_a_footer(&under))
}

use fleetd_bones::seat_passes::rules_off;

/// The text of Claude Code's box behind its `sign` and the rows drawn under it.
fn claude_box_over(screen: &str, sign: char) -> Option<(String, Vec<&str>)> {
    let rule = |row: &str| !row.trim().is_empty() && row.trim().chars().all(|c| c == '\u{2500}');
    let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let top = (1..rows.len()).rev().find(|&i| rows[i].starts_with(sign) && rules_off(rows[i - 1]))?;
    let bottom = (top + 1..rows.len()).find(|&i| rule(rows[i]))?;
    Some((rows[top..bottom].join(" ")[sign.len_utf8()..].to_owned(), rows[bottom + 1..].to_vec()))
}

/// The most rows Claude Code draws under its input box. More than that and the box is not the screen's live one.
const CLAUDE_FOOTER_ROWS: usize = 12;

/// Whether the rows drawn under a box are the program's footer and nothing else.
fn only_a_footer(under: &[&str]) -> bool {
    under.iter().filter(|row| !row.is_empty()).count() <= CLAUDE_FOOTER_ROWS && !under.iter().any(|row| rules_off(row) || row.trim_start().starts_with(CLAUDE_PROMPT))
}

/// The words Claude Code's menus end with. Its input box and footer never draw them ("esc to interrupt" is a turn's).
const MENU_FOOT: [&str; 4] = ["enter to confirm", "enter to select", "esc to cancel", "esc to exit"];

/// Whether `held`, the rows from a prompt sign on, are a menu's: the sign is the cursor of its options too ("❯ 1. Yes").
fn a_choice(held: &str, under: &[&str]) -> bool {
    let numbered = held.trim_start().split_once(['.', ')']).is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    let foot = |row: &str| MENU_FOOT.iter().any(|words| row.to_lowercase().contains(words));
    numbered || foot(held) || under.iter().any(|row| foot(row))
}

/// Whether Claude Code's input box is the live thing on `screen`, empty or not, a turn running over it or not. A
/// pane too short for the whole box ends at its bare prompt under the rule; a menu's cursor row always has words.
pub fn claude_box_live(screen: &str) -> bool {
    if let Some((held, under)) = claude_box_over(screen, CLAUDE_PROMPT) {
        return only_a_footer(&under) && !a_choice(&held, &under);
    }
    let rows: Vec<&str> = screen.lines().map(str::trim_end).filter(|row| !row.is_empty()).collect();
    matches!(rows[..], [.., over, last] if rules_off(over) && last.strip_prefix(CLAUDE_PROMPT).is_some_and(|held| held.trim().is_empty()))
}

/// What an automatic line's answer says of a Claude Code pane that shows no input box.
pub const UNKNOWN_PAGE: &str = "a page I cannot read stands there";
/// The most words of an unknown page's heading a refusal names.
const HEADING_WORDS: usize = 6;

/// The first words under the last rule (or box edge) of `screen`, where a dialog writes its heading, up to the first one that is
/// no plain word (a path, an address).
fn page_heading(screen: &str) -> Option<String> {
    let rows: Vec<&str> = screen.lines().collect();
    heading_of(&rows[rows.iter().rposition(|row| page_edge(row))? + 1..])
}

/// Whether `row` is the edge a page is drawn under: a rule, a box's top, or the thin block Claude Code 2.1.355 draws over its
/// account question (`tests/fixtures/claude-2.1.355-account-choose.txt`).
pub(crate) fn page_edge(row: &str) -> bool {
    matches!(row.trim().chars().next(), Some('\u{2500}' | '\u{256d}' | '\u{250c}' | '\u{2594}'))
}

/// The heading of the page whose rows are `rows`.
pub(crate) fn heading_of(rows: &[&str]) -> Option<String> {
    let words = rows.iter().map(|row| row.trim_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&c))).find(|row| !row.is_empty())?;
    let plain = |word: &&str| word.trim_end_matches(['?', '.', ',', ':', '!']).chars().all(|c| c.is_alphabetic() || c == '\'' || c == '-');
    let said = words.split_whitespace().take_while(plain).take(HEADING_WORDS).collect::<Vec<_>>().join(" ");
    (!said.is_empty()).then_some(said)
}

/// Why an automatic line waits before a Claude Code pane whose screen is `screen`, or Ok while its input box shows. The host's
/// draft is no proof: Orca names none for an empty box and none under a dialog.
fn claude_page(screen: Result<String, HostError>) -> Result<(), String> {
    match screen {
        Err(e) => Err(format!("its screen could not be read ({e}), so whether its input box shows is unknown")),
        Ok(screen) if screen.trim().is_empty() => Err(format!("{UNKNOWN_PAGE} (its screen reads blank)")),
        Ok(screen) if claude_box_live(&screen) => Ok(()),
        Ok(screen) => Err(match page_heading(&screen) {
            Some(said) => format!("{UNKNOWN_PAGE} (it begins {said:?})"),
            None => UNKNOWN_PAGE.to_owned(),
        }),
    }
}

/// [`claude_page`] on `handle` now. A screen caught between two draws is looked at once more after `settle_s`; a question fleet
/// knows keeps its own answer ([`crate::cliprompt::ASKING`]).
fn claude_box_seen(host: &dyn PaneHost, handle: &str, settle_s: f64, sleep: &mut dyn FnMut(f64)) -> Result<(), HostError> {
    let look = || claude_page(host.tail(handle, SUBMIT_TAIL_LINES));
    if look().is_ok() { return Ok(()); }
    sleep(settle_s);
    look().map_err(|why| host.at_question(handle).unwrap_or_else(|| HostError::refused(why)))
}

/// `(Some(true), n)`: the box no longer holds the line after `n` extra Enters. `(Some(false), n)`: it still does after
/// all `n`. `(None, n)`: no box read (the screen did not read, or frames no input box this reads), and no Enter typed
/// past that point: a key into a screen that is not proved to show the line could answer a dialog. A screen at one of
/// `questions` reads no box either, even with the line still drawn in the box above it: the line's own Enter opened it.
pub fn submitted(host: &dyn PaneHost, handle: &str, line: &str, submit: Submit, questions: &[crate::cliprompt::Prompt], sleep: &mut dyn FnMut(f64)) -> (Option<bool>, u32) {
    let mut enters = 0;
    loop {
        sleep(submit.settle_s);
        let screen = host
            .tail(handle, SUBMIT_TAIL_LINES)
            .ok()
            .filter(|screen| crate::cliprompt::no_key_page(screen).is_none() && crate::cliprompt::asking(screen, questions).is_none());
        match screen.and_then(|screen| box_holds_line(host, handle, &screen, line)) {
            None => return (None, enters),
            Some(false) => return (Some(true), enters),
            Some(true) if enters >= submit.enters => return (Some(false), enters),
            Some(true) => {
                if host.send(handle, "", true).is_err() {
                    return (Some(false), enters);
                }
                enters += 1;
            }
        }
    }
}

/// Whether the pane's input box holds `line`, by the host's own read of the box where it has one: Orca draws the box bare on
/// its screen whatever it holds and names the text as the draft. A host that names none is asked by its screen, which
/// must still draw a box; one whose read fails says nothing.
fn box_holds_line(host: &dyn PaneHost, handle: &str, screen: &str, line: &str) -> Option<bool> {
    if host.reads_composer() {
        match host.draft(handle) {
            Some(Ok((held, DraftState::String))) => return Some(text_is_line(&held, line)),
            Some(Err(_)) => return None,
            _ => {}
        }
    }
    holds_line(screen, line)
}

/// Whether the input box on `screen` holds `line`: `None` when the screen frames no input box this reads, `Some(false)` for an empty box or one holding other text, `Some(true)` when the box's first non-blank characters stand in the line (compared with all white space dropped, so the box's wrapping cannot split a word apart), or the box shows only the harness's own `[Pasted text #N]` placeholder for it.
pub fn holds_line(screen: &str, line: &str) -> Option<bool> {
    let held = match claude_box(screen) {
        Some(held) => held,
        None => orca::screen_box(screen)?,
    };
    Some(text_is_line(&held, line))
}

/// Whether the input box on `screen` holds `line` and nothing else: every character in it is the line's (or it is the paste
/// placeholder), so an Enter there sends no words of a person's.
pub(crate) fn box_is_only(screen: &str, line: &str) -> bool {
    let Some(held) = claude_box(screen).or_else(|| orca::screen_box(screen)) else { return false };
    text_is_line(&held, line) && (paste_mark(&squeeze(&held), line) || squeeze(line).contains(&squeeze(&held)))
}

fn squeeze(s: &str) -> String { s.chars().filter(|c| !c.is_whitespace()).collect() }

/// What stands on `screen` under the last row that is a piece of `line`, wide enough to be no chance: None while no row is.
/// A program draws a line it took into its talk, wrapped, behind a mark of its own; a panel beside it stands after a gap.
pub(crate) fn under_line(screen: &str, line: &str) -> Option<String> {
    let line = squeeze(line);
    let enough = line.chars().count().min(24);
    let rows: Vec<&str> = screen.lines().collect();
    let last = rows.iter().rposition(|row| {
        let row = squeeze(row.trim_start_matches(|c: char| !c.is_alphanumeric()).split("   ").next().unwrap_or_default());
        row.chars().count() >= enough && line.contains(&row)
    })?;
    Some(rows[last + 1..].join("\n"))
}

/// From here on keys take longer than a paste, and OpenCode draws the paste as one mark (1.1 s for 1,100 keys, 0.1 s pasted).
const PASTE_FROM_CHARS: usize = 150;

/// Whether `text` goes into the pane as a paste. A `!` alone is the key that opens the shell's line, a long line behind a `/` a
/// command, and a long one without its Enter words of a person's, who shall see them. A program that did not read is typed
/// nothing: a line that would run is never tried.
fn as_paste(host: &dyn PaneHost, handle: &str, text: &str, enter: bool) -> Result<bool, HostError> {
    let long = enter && text.chars().count() >= PASTE_FROM_CHARS && !text.starts_with('/');
    Ok(text != SHELL_SIGN && (long || text.contains('!')) && host.pastes(handle)?)
}

/// `text` as it may stand in a paste: no control character, which could end the paste and leave the rest as keys.
fn paste_words(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

/// `text` as one paste, for a host that hands on what it is given.
fn bracketed(text: &str) -> String {
    format!("\u{1b}[200~{}\u{1b}[201~", paste_words(text))
}

/// Whether `held`, a box's text without white space, is what a program draws for a paste of `line`: Claude Code's
/// `[Pasted text #N]`, or OpenCode's `[Pasted ~N lines]` with the line's own count.
fn paste_mark(held: &str, line: &str) -> bool {
    held.starts_with("[Pastedtext#") && held.ends_with(']') || held == format!("[Pasted~{}lines]", line.matches('\n').count() + 1)
}

/// Whether `held`, a box's text, is `line` or the program's paste placeholder for it.
fn text_is_line(held: &str, line: &str) -> bool {
    let squeeze = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let held = squeeze(held);
    if held.is_empty() {
        return false;
    }
    if paste_mark(&held, line) {
        return true;
    }
    // Text shorter than the head is the line only when it is the whole line: a person's first letters are found in any line.
    let (line, head) = (squeeze(line), held.chars().take(SUBMIT_HEAD_CHARS).collect::<String>());
    if head.chars().count() < SUBMIT_HEAD_CHARS { held == line } else { line.contains(&head) }
}

/// Whether `screen` draws an input box [`holds_line`] reads, empty or not.
pub(crate) fn shows_input_box(screen: &str) -> bool {
    box_words(screen).is_some()
}

/// The words standing in the input box `screen` draws, or None where it draws none.
pub(crate) fn box_words(screen: &str) -> Option<String> {
    claude_box(screen).or_else(|| orca::screen_box(screen))
}

/// The host `seats.pane_host` names, when its `present()` says this box can reach it.
///
/// A host that is absent here is `Ok(None)` — an answer, not an error; a host that would not build is
/// the error.
///
/// The name and the box travel together as [`DetectedHost`] so the tuple type names them.
pub type DetectedHost = (String, Box<dyn PaneHost>);

pub fn detect(settings: &dyn Settings) -> Result<Option<DetectedHost>, HostError> {
    let name = settings.text("seats.pane_host")?;
    if name.trim() == AUTO_HOST {
        return auto_pick(settings).map(Some);
    }
    match host_of(settings, &name) {
        Ok(host) => Ok(host.present().then_some((name, host))),
        Err(HostError::NotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Split a host name into its adapter and its node's alias (`tmux@node-a` -> `("tmux", Some("node-a"))`).
pub fn split(name: &str) -> (&str, Option<&str>) {
    match name.split_once('@') {
        Some((adapter, node)) => (adapter, Some(node)),
        None => (name, None),
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Whether the host's own adapter reaches a node's panes (`tmux` does; `orca`, `headless` and `herdr` do not).
pub fn node_reach(adapter: &str) -> bool {
    adapter == "tmux"
}


/// Why a send may not type blind into a pane, or `Pass` when it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// The box is empty (or only placeholder chrome): type as the caller asked.
    Pass,
    /// A person is in a Claude Code pane: nothing is typed there now.
    Person {
        /// Why a person is present (a proven owner prompt, or the box changing between two reads).
        why: String,
    },
    /// A pane whose box counts is not proven empty (unreadable, unknown, or holding text): no send.
    Refuse {
        /// Why the read failed, for the answer the caller returns.
        why: String,
    },
}

pub fn is_placeholder_chrome(text: &str) -> bool {
    let flat = collapse_blanks(text);
    flat.is_empty() || flat.eq_ignore_ascii_case("press up to edit queued messages")
}

pub fn collapse_blanks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for word in text.split_whitespace() {
        if gap {
            out.push(' ');
        }
        out.push_str(word);
        gap = true;
    }
    out
}

/// Does the box hold text a person may have typed (non-empty and not placeholder chrome)?
pub fn holds_text(draft: &str) -> bool {
    if is_placeholder_chrome(draft) {
        return false;
    }
    !collapse_blanks(draft).is_empty() && collapse_blanks(draft).to_lowercase() != "press up to edit queued messages"
}

/// The words of a refusal at a box nothing proves: the reach alarm waits `chat.reach_no_box_s` on it.
pub const BOX_UNKNOWN: &str = "the pane's input box is unknown";
/// Why it is, at an OpenCode window whose model row is still blank or names none it can use.
pub const NO_MODEL_YET: &str = "its program has no model ready, so a line sent now would be lost";

/// The one decision every fleet send makes before it types: may this send be blind?
///
/// `draft` is the box read; `agent` the CLI the host names in the pane; `person` why a person is
/// seen (from [`attended`]).
pub fn gate_send(draft: &Draft, agent: Option<&str>, person: Option<String>) -> Gate {
    if !draft_counts(agent) {
        return match person {
            Some(why) => Gate::Person { why },
            None => Gate::Pass,
        };
    }
    match draft {
        Ok((text, state)) if state.is_string() => {
            if text.is_empty() {
                Gate::Pass
            } else {
                Gate::Refuse {
                    why: "its input box holds text".to_owned(),
                }
            }
        }
        Ok((_, state)) => Gate::Refuse {
            why: format!("a page I cannot read: {BOX_UNKNOWN} (draft {state:?})"),
        },
        Err(err) => Gate::Refuse {
            why: format!("the pane's input box could not be read ({err})"),
        },
    }
}

pub const SUGGESTING: [&str; 3] = ["claude", "claude-native", "claude-proxy"];

pub fn draft_counts(agent: Option<&str>) -> bool {
    match agent {
        Some(name) => !SUGGESTING.contains(&name.trim().to_lowercase().as_str()),
        None => true,
    }
}

/// First by its terminal's session leader (`leader`, the session field of `/proc/<pid>/stat`), which a host row names:
/// that binding survives a host that reissues its handles, as Orca does when it reattaches an orphaned terminal. Two
/// live rows led by one session bind nothing. Else by the handle the process's environ carries (`handle`), the one its
/// pane had when it started. A title never binds.
pub fn pane_of<'a>(leader: Option<i64>, handle: Option<&str>, rows: &'a [Pane]) -> Option<&'a Pane> {
    let live: Vec<&Pane> = rows.iter().filter(|row| row.alive && !row.handle.is_empty()).collect();
    if let Some(leader) = leader.filter(|leader| *leader != 0) {
        let led: Vec<&Pane> = live.iter().copied().filter(|row| row.leader == Some(leader)).collect();
        match led.len() {
            1 => return Some(led[0]),
            0 => {}
            _ => return None,
        }
    }
    let handle = handle.filter(|handle| !handle.is_empty())?;
    live.into_iter().find(|row| row.handle == handle)
}

/// The sleep is a parameter so the decision is deterministic under test: it advances the caller's clock by
/// `seats.presence_settle_s`.
pub fn attended(read: &mut dyn FnMut() -> Draft, settle_s: f64, sleep: &mut dyn FnMut(f64)) -> Option<String> {
    if settle_s > 0.0 {
        let (first, second) = match (read(), {
            sleep(settle_s);
            read()
        }) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return None,
        };
        if collapse_blanks(&first.0) != collapse_blanks(&second.0) {
            return Some(format!(
                "its box changed between two reads {settle_s}s apart (seats.presence_settle_s)"
            ));
        }
    }
    None
}

/// The panes a typer of fleet's is at now, and the word that one of them is free.
static TYPING_AT: (std::sync::Mutex<BTreeSet<String>>, std::sync::Condvar) = (std::sync::Mutex::new(BTreeSet::new()), std::sync::Condvar::new());

/// One typer's exclusive turn at a pane, till it is dropped.
pub(crate) struct PaneTurn(String);

pub(crate) const PANE_BUSY: &str = "fleet is still typing another line into its pane";

/// The longest a typer waits for another: a line and its Enter take a few seconds. A host that hangs blocks nobody else.
const PANE_TURN_S: std::time::Duration = std::time::Duration::from_secs(10);

/// Wait until no other typer of fleet's in this process is at pane `handle`, then take it: one's line and Enter
/// move the box, and another's two reads ([`attended`]) took that for a person. After [`PANE_TURN_S`] a busy pane
/// stays with its owner: the caller must retry without probing the moving box.
pub(crate) fn pane_turn(handle: &str) -> Option<PaneTurn> {
    let at = TYPING_AT.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut at, _) = TYPING_AT.1.wait_timeout_while(at, PANE_TURN_S, |at| at.contains(handle)).unwrap_or_else(std::sync::PoisonError::into_inner);
    at.insert(handle.to_owned()).then(|| PaneTurn(handle.to_owned()))
}

impl Drop for PaneTurn {
    fn drop(&mut self) {
        TYPING_AT.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
        TYPING_AT.1.notify_all();
    }
}

pub const BOX_OPEN: char = '\u{27E6}';
pub const BOX_CLOSE: char = '\u{27E7}';
const BOX_BACKSPACE: &str = "\u{7f}";
const BOX_CLEAR: &str = "\u{15}";
/// The one key [`box_probe`] types and takes back.
const PROBE_KEY: &str = "x";
/// Why a send refused behind a probe that proved the box empty: its key would not come out again.
const OWN_KEY_STAYS: &str = "fleet's own probe key did not leave the input box after two backspaces; no person typed it";
const BOX_ENTER: &str = "\r";
pub(crate) const KEY_SETTLE_S: f64 = 0.35;
const BOX_POLL_S: f64 = 3.0;

fn box_fold(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

pub fn after_notice(held: &str, notice: &str) -> Option<String> {
    let want = box_fold(notice);
    if want.is_empty() { return None; }
    let flat = box_fold(held);
    let at_byte = flat.find(&want)?;
    let stop = flat[..at_byte].chars().count() + want.chars().count();
    let mut seen = 0;
    for (idx, ch) in held.char_indices() {
        if seen >= stop { return Some(held[idx..].to_owned()); }
        if !ch.is_whitespace() { seen += 1; }
    }
    Some(String::new())
}

pub struct BoxClock<'a> {
    pub sleep: &'a mut dyn FnMut(f64),
    pub now: &'a mut dyn FnMut() -> f64,
}

/// Why a send refused on text at rest in the box that is not the program's grey suggestion: a person's unsent line (or a
/// line a send left there), which nothing types over. The waker counts how long it stands (600 s limit) by these
/// words.
pub const PERSONS_LINE: &str = "a person's line is in the box";
/// Why no line goes where the screen shows text in a box the host does not name, and the one-key probe told nothing either.
pub const UNTOLD_BOX: &str = "I could not tell whether somebody has half a line there, nothing was typed";

/// Type `text` and Enter into a Claude Code box the one-key probe ([`box_probe`]) proves empty.
///
/// `ready`, when given, is the caller's last check: it runs once the box is proven empty and before the line is typed, and an
/// `Err` types nothing. Enter goes only while the box reads exactly the line; a key that landed beside it is left in the box.
pub fn probed_send(host: &dyn PaneHost, handle: &str, text: &str, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Result<(), String> {
    let keys = |k: &str, clock: &mut BoxClock<'_>| box_keys(host, handle, k, clock).map_err(|e| e.to_string());
    match box_probe(host, handle, clock).map_err(|e| e.to_string())? {
        Some(left) if !holds_text(&left) => {}
        Some(_) => return Err(format!("{PERSONS_LINE}; nothing was typed or set aside")),
        None => return Err("its input box could not be proved empty; nothing was typed or set aside".to_owned()),
    }
    if claude_turn_runs(&screen_unless_moved(host, handle, None)?) { return Err("a turn started as its input box was read".to_owned()); }
    if let Some(check) = ready { check((clock.now)())?; }
    keys(text, clock)?;
    if let Some(held) = box_read(host, handle).filter(|s| box_fold(s) != box_fold(text)) {
        match after_notice(&held, text) {
            Some(after) => {
                keys(&BOX_BACKSPACE.repeat(text.chars().count() + after.chars().count()), clock)?;
                if !after.is_empty() { keys(&after, clock)?; }
            }
            None => keys(BOX_CLEAR, clock)?,
        }
        return Err("the box did not read exactly the line".to_owned());
    }
    keys(BOX_ENTER, clock)?;
    host.confirm_submitted(handle, text);
    Ok(())
}

/// The box's text after the one-key probe: `Some("")` when it proved empty, else what it reads (`None`: unread).
pub(crate) fn box_probe(host: &dyn PaneHost, handle: &str, clock: &mut BoxClock<'_>) -> Result<Option<String>, HostError> {
    let mut seen = box_read(host, handle);
    if seen.as_deref().is_some_and(|s| box_fold(s) == PROBE_KEY) && host.key_stands(handle, PROBE_KEY) {
        host.take_back(handle, BOX_BACKSPACE)?;
        (clock.sleep)(KEY_SETTLE_S);
        seen = box_read(host, handle);
    }
    if seen.as_deref().is_some_and(|s| box_fold(s).is_empty()) {
        return Ok(seen);
    }
    box_keys(host, handle, PROBE_KEY, clock)?;
    let probe = box_read(host, handle);
    // Straight after the read, no look at the screen between: a key a person types here would be the one taken back.
    host.take_back(handle, BOX_BACKSPACE)?;
    (clock.sleep)(KEY_SETTLE_S);
    if probe.as_deref().map(box_fold).as_deref() == Some(PROBE_KEY) {
        // The box held nothing, so a key still in it is fleet's own: one more backspace, then said as what it is, never called
        // a person's line a pass later.
        for again in [true, false] {
            if box_read(host, handle).as_deref().map(box_fold).as_deref() != Some(PROBE_KEY) {
                return Ok(Some(String::new()));
            }
            if again {
                host.take_back(handle, BOX_BACKSPACE)?;
                (clock.sleep)(KEY_SETTLE_S);
            }
        }
        return Err(HostError::refused(OWN_KEY_STAYS));
    }
    Ok(if seen.is_some() || probe.is_some() { box_read(host, handle) } else { None })
}

/// The screen at one look after a probe that found the box empty, or [`PERSONS_LINE`] where text stands in it that is not what stood there
/// before (`was`; `None` where the caller reads its own line back before Enter): the program may draw its suggestion again.
fn screen_unless_moved(host: &dyn PaneHost, handle: &str, was: Option<&str>) -> Result<String, String> {
    let (screen, draft) = host.look(handle, SUBMIT_TAIL_LINES).map_err(|e| e.to_string())?;
    if matches!(&draft, Ok((held, DraftState::String)) if holds_text(held) && was.is_some_and(|was| box_fold(was) != box_fold(held))) {
        return Err(PERSONS_LINE.to_owned());
    }
    Ok(screen)
}

/// How many rows over Claude Code's input box its working line can stand: a tip of two rows and a notice come between.
const CLAUDE_WORKING_ROWS: usize = 6;

/// Whether Claude Code draws a turn at work over its input box: a row from the edge, a star and a word with an ellipsis
/// (`✳ Frosting…`, its time and tokens only after some seconds). The row of a turn that ended says `Baked for 8s`, with none.
fn claude_turn_runs(screen: &str) -> bool {
    let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let Some(top) = (1..rows.len()).rev().find(|&i| rows[i].starts_with(CLAUDE_PROMPT) && rules_off(rows[i - 1])) else { return false };
    let works = |row: &&str| row.contains('\u{2026}') && row.chars().next().is_some_and(|c| c == '*' || crate::state::is_spinner_glyph(c));
    rows[..top - 1].iter().rev().filter(|row| !row.is_empty()).take(CLAUDE_WORKING_ROWS).any(works)
}

/// The box's read: its text, or `None` when the host cannot say (a failed read, a non-string state; presence.py `_reader`).
fn box_read(host: &dyn PaneHost, handle: &str) -> Option<String> {
    match host.draft(handle) {
        Some(Ok((text, state))) if state.is_string() => Some(text),
        _ => None,
    }
}

/// The box's one send: keys with no Enter, each given `KEY_SETTLE_S` to be drawn (presence.py `_keyer`).
fn box_keys(host: &dyn PaneHost, handle: &str, keys: &str, clock: &mut BoxClock<'_>) -> Result<(), HostError> {
    host.send(handle, keys, false)?;
    (clock.sleep)(KEY_SETTLE_S);
    Ok(())
}

/// `text` with its blanks folded, cut to `n` characters with an ellipsis (presence.py `_clip`).
fn box_clip(text: &str, n: usize) -> String {
    let flat = collapse_blanks(text);
    if flat.chars().count() <= n { flat } else { flat.chars().take(n - 1).chain(std::iter::once('\u{2026}')).collect() }
}

/// What [`wait_empty`] found in a box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoxWait {
    /// No person's text.
    Empty,
    /// A person's text still, and why nothing goes in.
    Held(String),
    /// It did not read, at two looks one after the other: not known, never taken for empty.
    Unread,
}

/// Wait up to `wait_s` for pane `handle`'s box to hold no person's text, never setting it aside or clearing it. `Err`
/// when the host refused a key. For a typer whose line ends the session (`fleet seat relaunch --now`'s exit), which nothing
/// asks again later.
///
/// A host with no box read waits on nothing, and a box proved empty is let in at once. One that does not read is
/// looked at once more, `settle_s` later, whatever time is left: the caller then decides. No host has a cheap way
/// to bring a pane a person scrolled back to its bottom first.
///
/// A screen-row host ([`PaneHost::reads_composer`] false) cannot prove a draft, so it waits for the row to hold still
/// between two reads `settle_s` apart and types nothing. A composer that holds text gets the bracketed
/// notice; the wait ends when the person sends their message (the box empties) or clears it to the notice alone (which
/// is taken back out). Past `wait_s` the notice is taken back out, the person's text is left exactly as it was, and the
/// answer names it.
pub fn wait_empty(host: &dyn PaneHost, handle: &str, wait_s: f64, why: &str, wait_key: &str, settle_s: f64, clock: &mut BoxClock<'_>) -> Result<BoxWait, HostError> {
    if host.draft(handle).is_none() {
        return Ok(BoxWait::Empty);
    }
    let wait_s = wait_s.max(0.0);
    let deadline = (clock.now)() + wait_s;
    if !host.reads_composer() {
        let mut last = box_read(host, handle).map(|row| box_fold(&row));
        loop {
            let left = deadline - (clock.now)();
            (clock.sleep)(match last.as_deref() {
                Some("") => return Ok(BoxWait::Empty),
                Some(_) if left <= 0.0 => {
                    return Ok(BoxWait::Held(format!("its input row kept changing for {wait_s:.0}s ({wait_key}), so a person may be typing there; nothing was typed over it")));
                }
                Some(_) => settle_s.min(left),
                None => settle_s,
            });
            let cur = box_read(host, handle).map(|row| box_fold(&row));
            if cur == last {
                return Ok(if cur.is_some() { BoxWait::Empty } else { BoxWait::Unread });
            }
            last = cur;
        }
    }
    let mut probed = box_probe(host, handle, clock)?;
    if probed.is_none() {
        (clock.sleep)(settle_s);
        probed = box_probe(host, handle, clock)?;
    }
    let seen = match probed {
        Some(s) if !box_fold(&s).is_empty() => s,
        Some(_) => return Ok(BoxWait::Empty),
        None => return Ok(BoxWait::Unread),
    };
    let notice = format!(" {BOX_OPEN}fleet\u{b7}notice: {why} needs this box empty; it waits up to {}s and never clears or sets aside your text. Send your message or clear the box.{BOX_CLOSE}", wait_s as i64);
    box_keys(host, handle, &notice, clock)?;
    let mut named = true;
    loop {
        let left = deadline - (clock.now)();
        let cur = box_read(host, handle);
        let emptied = cur.as_deref().is_some_and(|c| box_fold(c).is_empty());
        if emptied || (cur.is_none() && named && box_probe(host, handle, clock)?.as_deref() == Some("")) {
            return Ok(BoxWait::Empty);
        }
        named = cur.is_some();
        if cur.as_deref().is_some_and(|c| box_fold(c) == box_fold(&notice)) {
            box_keys(host, handle, &BOX_BACKSPACE.repeat(notice.chars().count()), clock)?;
            let cleared = box_read(host, handle).as_deref().is_none_or(|s| box_fold(s).is_empty()) || box_probe(host, handle, clock)?.as_deref() == Some("");
            return Ok(if cleared { BoxWait::Empty } else { BoxWait::Held("the box would not clear of fleet's own notice".to_owned()) });
        }
        if left <= 0.0 {
            break;
        }
        (clock.sleep)(BOX_POLL_S.min(left));
    }
    let held = box_read(host, handle);
    let typed = held.as_deref().and_then(|h| after_notice(h, &notice));
    if held.is_none() || typed.is_some() {
        // Out the notice and whatever they typed after it, then their words again without it (only the end can be
        // backspaced; an unread box gets the notice's own length).
        let after = typed.as_deref().unwrap_or("");
        box_keys(host, handle, &BOX_BACKSPACE.repeat(notice.chars().count() + after.chars().count()), clock)?;
        if !after.is_empty() {
            box_keys(host, handle, after, clock)?;
        }
    }
    Ok(BoxWait::Held(format!("its input box holds a person's draft ({} chars: \"{}\"), which fleet never types over or clears; it waited {wait_s:.0}s ({wait_key}) for the box to empty, and the draft is left as it was", seen.chars().count(), box_clip(&seen, 40))))
}


/// What the hold gate reads about a seat: whether it is held, and its episode token.
pub trait Holds {
    /// `(why, episode)` when the seat must not be typed into now, else `(None, None)`.
    fn hold_episode(&self, seat: &str) -> Result<(Option<String>, Option<String>), HostError>;
}

/// The hold gate's answer: may a typer type into `seat` now?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// Not held: the caller types.
    Clear,
    Held {
        /// Why the seat is held.
        why: String,
        /// The episode token: a lead is told once per `(seat, token)`.
        episode: String,
    },
}

/// An unreadable hold record reads as a hold: the caller types nothing (fail closed). `None` for the
/// holds object gates nothing, exactly as a seats double that carries no state object.
pub fn hold_gate(holds: Option<&dyn Holds>, seat: &str) -> Hold {
    let holds = match holds {
        Some(holds) => holds,
        None => return Hold::Clear,
    };
    match holds.hold_episode(seat) {
        Ok((None, _)) => Hold::Clear,
        Ok((Some(why), token)) => Hold::Held {
            episode: token.unwrap_or_else(|| episode_of(&why)),
            why,
        },
        Err(_) => Hold::Held {
            why: "its hold record did not read".to_owned(),
            episode: "hold-unread".to_owned(),
        },
    }
}

fn episode_of(why: &str) -> String {
    let collapsed: String = why
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    // A short, deterministic digest: FNV-1a 64, hex. (The base crate owns crypto; a dedupe token needs
    // no collision resistance an attacker can steer.)
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in collapsed.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------------------------
// The gated facade: the hold gate, then the presence gate, then the keys
// ---------------------------------------------------------------------------------------------

/// A host wrapped so that no fleet send reaches the pane without the hold gate and the presence gate.
///
/// Every fleet caller uses [`Gated::type_into`]; the raw [`PaneHost::send`] stays available to the
/// box's own keystrokes and to tests that drive a host directly.
pub struct Gated<'a> {
    host: &'a dyn PaneHost,
    holds: Option<&'a dyn Holds>,
    settle_s: f64,
    harness: Option<String>,
    /// The line is fleet's own ([`Gated::automatic`]).
    automatic: bool,
    /// [`Gated::lifting`].
    lift: Option<leftwords::Lift<'a>>,
}

/// The answer a gated send gives: typed, held, or refused with a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// The keys went out.
    Sent,
    /// The seat is held: nothing was typed.
    Held { why: String, episode: String },
    /// The pane's box could not be read: nothing was typed (fail closed).
    Refused(String),
    /// A person is in the pane, or their text stands in its box: nothing was typed.
    Present(String),
}

impl<'a> Gated<'a> {
    /// Wrap a host with the hold gate and the presence window (`seats.presence_settle_s`).
    pub fn new(host: &'a dyn PaneHost, holds: Option<&'a dyn Holds>, settle_s: f64) -> Self {
        Self {
            host,
            holds,
            settle_s,
            harness: None,
            automatic: false,
            lift: None,
        }
    }

    /// Words a person left in the box and forgot are lifted out for the line and put back behind it ([`leftwords`]).
    pub fn lifting(mut self, lift: leftwords::Lift<'a>) -> Self {
        self.lift = Some(lift);
        self
    }

    pub fn automatic(mut self, automatic: bool) -> Self {
        self.automatic = automatic;
        self
    }

    pub fn with_harness(mut self, harness: Option<&str>) -> Self {
        self.harness = harness.map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned);
        self
    }

    /// Type `text` into `seat`'s pane `handle`, through the hold gate and the presence gate. A person's text in the box, moving
    /// or at rest, is [`Typed::Present`]: nothing is typed and the caller asks again later.
    pub fn type_into(&self, seat: &str, handle: &str, text: &str, sleep: &mut dyn FnMut(f64)) -> Typed {
        let t = std::cell::Cell::new(0.0);
        let mut advance = |s: f64| { sleep(s); t.set(t.get() + s); };
        let mut clock_at = || t.get();
        let mut clock = BoxClock { sleep: &mut advance, now: &mut clock_at };
        self.type_into_bounded(seat, handle, text, &mut clock, None)
    }

    /// The agent a send judges the pane by: the host's word, else the record's harness unless the pane is a bare shell.
    fn agent_in(&self, handle: &str) -> Option<String> {
        let row = self.host.list(None).ok().and_then(|rows| rows.into_iter().find(|r| r.handle == handle));
        let shell = row.as_ref().is_some_and(|r| r.shell);
        row.and_then(|r| r.agent).filter(|a| !a.trim().is_empty()).or_else(|| if shell { None } else { self.harness.clone() })
    }

    /// The `seats.blocking_prompts` answer path: a dialog's KEYS are bytes, not a line — `enter` is sent only when the
    /// row spells it, so `1` selects grok's allow-once without submitting a turn.
    ///
    /// A blocking modal dialog has no empty CLI composer on screen (Orca reads `DraftState::Missing`/`Null`; tmux's
    /// cursor sits on a menu row), so this path cannot require `gate_send`'s empty-composer proof: it gates on holds,
    /// a box that moves between two reads (`seats.presence_settle_s`), fails closed on an unreadable draft slot, and refuses
    /// a non-empty composer when the host reads one.
    ///
    /// The answer is `prompt`'s own ([`crate::cliprompt::answer`]), `step_s` the longest one arrow key may take to show.
    pub fn answer_into(&self, seat: &str, handle: &str, prompt: &crate::cliprompt::Prompt, step_s: f64, sleep: &mut dyn FnMut(f64)) -> Typed {
        if let Some(refused) = self.dialog_gate(seat, handle, sleep) { return refused; }
        let read = || self.host.tail(handle, SUBMIT_TAIL_LINES).map_err(|e| e.to_string());
        let send = |keys: &str| self.host.answer(handle, keys).map_err(|e| e.to_string());
        crate::cliprompt::answer(prompt, step_s, &read, &send, sleep).map_or_else(Typed::Refused, |()| Typed::Sent)
    }

    /// Why no answer may go into `seat`'s dialog now, or None.
    fn dialog_gate(&self, seat: &str, handle: &str, sleep: &mut dyn FnMut(f64)) -> Option<Typed> {
        if let Hold::Held { why, episode } = hold_gate(self.holds, seat) {
            return Some(Typed::Held { why, episode });
        }
        let mut read = || -> Draft { self.host.draft(handle).unwrap_or(Err(HostError::unreadable("no draft slot"))) };
        if let Some(why) = attended(&mut read, self.settle_s, sleep) {
            return Some(Typed::Present(why));
        }
        match self.host.draft(handle) {
            Some(Err(err)) => Some(Typed::Refused(format!("the pane's input box could not be read ({err})"))),
            Some(Ok((text, DraftState::String))) if self.host.reads_composer() && !text.is_empty() => Some(Typed::Refused("its input box holds text".to_owned())),
            _ => None,
        }
    }

    /// Why an automatic line waits before a Claude Code pane that shows no input box ([`claude_box_seen`]), or None.
    fn no_box(&self, handle: &str, clock: &mut BoxClock<'_>) -> Option<Typed> {
        claude_box_seen(self.host, handle, self.settle_s, clock.sleep).err().map(|e| Self::unsent(e.to_string()))
    }

    /// Why a line of fleet's own waits at a box nobody read, in the words the reach alarm knows, or None. A host that reads the
    /// screen answers an empty row for any page, so there an empty box is one the screen draws.
    fn unread_box(&self, handle: &str, draft: &Draft, counts: bool) -> Option<String> {
        let drawn = || self.host.tail(handle, SUBMIT_TAIL_LINES).is_ok_and(|screen| orca::screen_box(&screen).is_some());
        match draft {
            Err(e) => Some(format!("{BOX_UNKNOWN} (it could not be read: {e})")),
            Ok(_) if self.host.reads_composer() => None,
            Ok((_, DraftState::Unknown)) => Some(format!("{BOX_UNKNOWN} (its screen shows none)")),
            Ok((held, _)) => (counts && held.is_empty() && !drawn()).then(|| format!("{BOX_UNKNOWN} (its screen shows none)")),
        }
    }

    /// A line the host refused. One refused at its CLI's own question, or at a page fleet does not know, is HELD, the answer every resident pass spends
    /// nothing on, so it is asked again once the question is gone; any other is refused.
    fn unsent(why: String) -> Typed {
        if why.contains(&format!("[{}]", crate::cliprompt::ASKING)) || why.contains(UNKNOWN_PAGE) {
            Typed::Held { episode: episode_of(&why), why }
        } else { Typed::Refused(why) }
    }

    /// [`Gated::type_into`] on the caller's clock. `ready`, when given, is the caller's last check before the line is typed: an
    /// `Err` types nothing.
    pub fn type_into_bounded(&self, seat: &str, handle: &str, text: &str, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Typed {
        let Some(turn) = pane_turn(handle) else {
            return Typed::Held { why: PANE_BUSY.to_owned(), episode: episode_of(PANE_BUSY) };
        };
        self.type_in_turn(&turn, seat, text, clock, ready)
    }

    /// [`Gated::type_into_bounded`] in a turn at the pane the caller already holds, for one that reads the seat's state first.
    pub(crate) fn type_in_turn(&self, turn: &PaneTurn, seat: &str, text: &str, clock: &mut BoxClock<'_>, mut ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Typed {
        let handle = turn.0.as_str();
        if let Some(lift) = &self.lift { leftwords::told(self.host, handle, lift); }
        if let Hold::Held { why, episode } = hold_gate(self.holds, seat) { return Typed::Held { why, episode }; }
        let agent = self.agent_in(handle);
        let counts = draft_counts(agent.as_deref());
        // OPENCODE DRAWS ITS BOX SECONDS BEFORE IT KNOWS ITS MODEL, and an Enter in between is lost: the line stands
        // unsent, or a page "Connect an integration" opens over it, and from then on it reads as somebody's draft and
        // holds every other line. Its own commands (`/exit`) need no model.
        if counts && !text.starts_with('/') && self.host.tail(handle, SUBMIT_TAIL_LINES).is_ok_and(|screen| orca::waits_for_model(&screen)) {
            return Typed::Refused(format!("{BOX_UNKNOWN} ({NO_MODEL_YET})"));
        }
        // Claude Code's line is not touched, so it waits, and whoever asked hears of it as of words left there.
        if !counts && self.host.tail(handle, SUBMIT_TAIL_LINES).is_ok_and(|screen| claude_in_shell(&screen)) {
            if let Some(lift) = &self.lift {
                leftwords::seen(handle, SHELL_SIGN, lift.after_s);
                leftwords::refused(handle, lift.after_s);
            }
            return Typed::Present(IN_SHELL_MODE.to_owned());
        }
        // Before the probe's own key, and once more as the last look before the line.
        if let Some(refused) = (self.automatic && !counts).then(|| self.no_box(handle, clock)).flatten() { return refused; }
        let mut read = || -> Draft { self.host.draft(handle).unwrap_or(Err(HostError::unreadable("no draft slot"))) };
        let person = if counts { None } else { attended(&mut read, self.settle_s, clock.sleep) };
        let draft = read();
        // TEXT AT REST IN A CLAUDE CODE BOX IS ASKED, NOT GUESSED: it is the program's grey suggestion or a person's half
        // line, and the line and its Enter went in behind either. One key tells them apart ([`box_probe`]): a suggestion
        // is gone and the line goes as before; a half line is a person's, and nothing is typed. A box the host answered
        // without a rendered screen is asked the same way. A host that reads the screen and not the box (tmux, herdr) is
        // asked so for fleet's own lines, whose box was just seen. A person's line is refused in words that say so
        // ([`PERSONS_LINE`]). A host that names no draft says so for an empty box and for one it cannot read: text its
        // screen shows there is asked too.
        let unnamed = !counts && self.host.reads_composer() && matches!(&draft, Ok((_, DraftState::Missing | DraftState::Null | DraftState::NonString)))
            && self.host.tail(handle, SUBMIT_TAIL_LINES).is_ok_and(|screen| claude_box_live(&screen) && claude_box(&screen).is_some_and(|held| holds_text(&held)));
        let asked = unnamed || match &draft {
            Ok((held, DraftState::String)) => holds_text(held),
            Ok((_, state)) => *state == DraftState::Unknown,
            Err(_) => false,
        };
        if let Some(why) = self.automatic.then(|| self.unread_box(handle, &draft, counts)).flatten() { return Typed::Refused(why); }
        if person.is_none() && asked && !counts && (self.host.reads_composer() || self.automatic) {
            match box_probe(self.host, handle, clock) {
                Ok(Some(left)) if !holds_text(&left) => {
                    if let Err(why) = screen_unless_moved(self.host, handle, draft.as_ref().ok().map(|(was, _)| was.as_str())) { return Typed::Present(why); }
                }
                Ok(Some(_)) => return Typed::Present(PERSONS_LINE.to_owned()),
                Ok(None) => return Typed::Refused(if unnamed { UNTOLD_BOX } else { "its input box could not be read" }.to_owned()),
                Err(e) => return Self::unsent(e.to_string()),
            }
        }
        if let Some(sent) = self.past_left_words(handle, text, &draft, counts, clock, &mut ready) { return sent; }
        match gate_send(&draft, agent.as_deref(), person) {
            Gate::Pass => {}
            Gate::Refuse { why } => return Typed::Refused(why),
            Gate::Person { why } => return Typed::Present(why),
        }
        if let Some(check) = ready {
            if let Err(why) = check((clock.now)()) { return Typed::Refused(why); }
        }
        if let Some(refused) = (self.automatic && !counts).then(|| self.no_box(handle, clock)).flatten() { return refused; }
        self.host.send(handle, text, true).map_or_else(|e| Self::unsent(e.to_string()), |()| Typed::Sent)
    }

    /// The line past words a person left in the box and forgot ([`leftwords`]), or None: the box holds none, or they stay, and the
    /// gate refuses as ever. A command of the program's own (`/exit`) lifts none: there may be no box to put them back into.
    fn past_left_words(&self, handle: &str, text: &str, draft: &Draft, counts: bool, clock: &mut BoxClock<'_>, ready: &mut Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Option<Typed> {
        let lift = self.lift.as_ref().filter(|_| counts)?;
        let Ok((words, DraftState::String)) = draft else { return None };
        if words.is_empty() {
            leftwords::gone(handle);
            return None;
        }
        let mut read = || -> Draft { self.host.draft(handle).unwrap_or(Err(HostError::unreadable("no draft slot"))) };
        let lifted = if leftwords::seen(handle, words, lift.after_s) && !text.starts_with('/') && leftwords::liftable(self.host, handle, words, text) && attended(&mut read, self.settle_s, clock.sleep).is_none() {
            if let Some(Err(why)) = ready.as_mut().map(|check| check((clock.now)())) { return Some(Typed::Refused(why)); }
            leftwords::out(self.host, handle, words, lift, clock)
        } else { None };
        let Some(lifted) = lifted else {
            leftwords::refused(handle, lift.after_s);
            leftwords::told(self.host, handle, lift);
            return None;
        };
        // Its Enter is given once: whatever becomes of the words, a line that went in is never typed again.
        let sent = self.host.send(handle, text, true);
        leftwords::back(self.host, handle, &lifted, lift, clock);
        leftwords::gone(handle);
        Some(sent.map_or_else(|e| Self::unsent(e.to_string()), |()| Typed::Sent))
    }
}

/// Maximum number of pane screens held in the process's LRU tail cache.
const PANE_TAIL_CACHE_ENTRIES: usize = 512;

/// Bounded screen cache capacity for `Hosts`.
pub fn tail_cache_entries(_settings: &dyn Settings) -> Result<usize, HostError> {
    Ok(PANE_TAIL_CACHE_ENTRIES)
}

pub(crate) fn dedupe_panes(rows: Vec<Pane>) -> Result<Vec<Pane>, HostError> {
    let mut seen = BTreeSet::new();
    for row in &rows {
        if row.handle.trim().is_empty() {
            return Err(HostError::Unreadable(
                "pane list has an empty handle".to_owned(),
            ));
        }
        if !seen.insert(row.handle.clone()) {
            return Err(HostError::Unreadable(format!(
                "pane list names handle {:?} twice",
                row.handle
            )));
        }
    }
    Ok(rows)
}


/// What each adapter declares so a hook rung can read a pane send without naming a host.
#[derive(Debug, Clone, Default)]
pub struct Slots {
    /// The programs an agent types to drive this host.
    pub programs: Vec<&'static str>,
    /// `{program: [(verb, subverb), ...]}`: the spellings that type into a pane.
    pub sends: BTreeMap<&'static str, Vec<Vec<&'static str>>>,
    /// `{program: [flag, ...]}`: the flags that name the pane a send types into.
    pub targets: BTreeMap<&'static str, Vec<&'static str>>,
    /// `{program: [flag, ...]}`: the flags a send carries its text in.
    pub texts: BTreeMap<&'static str, Vec<&'static str>>,
    /// `{program: [flag, ...]}`: the flags that submit a send in the same call.
    pub submits: BTreeMap<&'static str, Vec<&'static str>>,
}

pub fn slots() -> Slots {
    let mut merged = Slots::default();
    for part in [orca::slots(), tmux::slots(), headless::slots(), herdr::slots()] {
        for program in part.programs {
            if !merged.programs.contains(&program) {
                merged.programs.push(program);
            }
        }
        for (program, spellings) in part.sends {
            merged.sends.entry(program).or_default().extend(spellings);
        }
        for (program, flags) in part.targets {
            merged.targets.entry(program).or_default().extend(flags);
        }
        for (program, flags) in part.texts {
            merged.texts.entry(program).or_default().extend(flags);
        }
        for (program, flags) in part.submits {
            merged.submits.entry(program).or_default().extend(flags);
        }
    }
    merged
}

// ---------------------------------------------------------------------------------------------
// The adapters
// ---------------------------------------------------------------------------------------------


// The primitives below are the project's ONE primitive layer for a pane host's CLI: a bounded child
// process, its exit status as one line, and POSIX quoting. They live here rather than inside `orca`
// because the tmux adapter runs a CLI too, and a second runner is refused at review.

pub(crate) fn failed(rc: i32, said: &str) -> String {
    if rc < 0 {
        return format!("crashed (signal {}, rc {rc})", -rc);
    }
    let noise = |line: &str| {
        line.contains("**:")
            || line.contains("-WARNING")
            || line.contains("-ERROR")
            || line.contains("-DEBUG")
            || line.contains("-INFO")
            || line.contains("-CRITICAL")
            || line.contains("-MESSAGE")
            || line.contains("assertion '")
    };
    let own: Vec<&str> = said
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !noise(l))
        .collect();
    match own.last() {
        Some(last) => {
            let clipped: String = last.chars().take(160).collect();
            format!("rc {rc} - {clipped}")
        }
        None => format!("probe failed (rc {rc})"),
    }
}

pub(crate) fn stderr_or<'a>(stdout: &'a str, stderr: &'a str) -> String {
    if stderr.trim().is_empty() {
        stdout.to_owned()
    } else {
        stderr.to_owned()
    }
}

pub(crate) use fleetd_infra::shell::quote as shlex_quote;

/// Fleet's state folder as a pane host reads it: the setting `seats.state_root`, else the process's own
/// `FLEETD_STATE_ROOT`. None: the caller has none, and no folder is guessed.
pub(crate) fn state_root_word(settings: &dyn Settings, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let full = |word: &String| !word.trim().is_empty();
    settings.text("seats.state_root").ok().filter(full).or_else(|| env("FLEETD_STATE_ROOT").filter(full)) // fail-open-allow: an unread setting falls to the environment's root; with neither, the writer refuses
}

/// The longest start line typed as it is.
pub(crate) const TYPED_LINE_MAX: usize = 1000;

/// A start line kept in a file of this user alone, for a host that would have to type one too long to be typed: a
/// shell runs the file, and its first line removes it. One file per start, under `<state root>/start-lines`. The line
/// holds what the seat is given, so no refusal quotes it.
// writes: fleet's own
pub(crate) fn line_file(state_root: Option<&std::path::Path>, line: &str) -> Result<std::path::PathBuf, HostError> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let refused = |why: String| HostError::refused(format!("the start line is too long to type and cannot be kept in a file: {why}; nothing was typed"));
    let dir = state_root.ok_or_else(|| refused("this caller has no state root".to_owned()))?.join("start-lines");
    fleetd_infra::fs::create_private_dirs(&dir).map_err(|e| refused(format!("{}: {e}", dir.display())))?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!("{}-{nanos}-{seq}.sh", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path) // fail-open-allow: a write open; its error refuses the start
        .map_err(|e| refused(format!("{}: {e}", path.display())))?;
    let text = format!("rm -f -- {}\n{line}\n", shlex_quote(&path.to_string_lossy()));
    if let Err(e) = file.write_all(text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(refused(format!("{}: {e}", path.display())));
    }
    Ok(path)
}

const MAX_HOST_DURATION_S: f64 = 86_400.0 * 365.0;

fn safe_duration_secs(s: f64, min_s: f64) -> std::time::Duration {
    if !s.is_finite() || s <= min_s {
        fleetd_infra::time::safe_duration_secs(min_s)
    } else {
        fleetd_infra::time::safe_duration_secs(s.min(MAX_HOST_DURATION_S))
    }
}

pub(crate) fn sleep_short(s: f64) {
    if s.is_finite() && s > 0.0 {
        std::thread::sleep(safe_duration_secs(s, 0.0));
    }
}

/// Run `cmd` to completion within `cap` seconds, killing it on timeout, and return its captured output.
pub(crate) fn run_capped(cmd: &mut std::process::Command, cap: f64) -> Result<std::process::Output, String> {
    // A finite, non-negative cap. `None` is never an unbounded wait here: the caller passes the
    // configured `seats.host_timeout_s`, so a positive finite cap always arrives.
    let dur = safe_duration_secs(cap, 0.0);
    let got = fleetd_infra::child::bounded(cmd, None, dur).map_err(|err| format!("{err}"))?;
    match got.status {
        Some(status) => Ok(std::process::Output { status, stdout: got.out, stderr: got.err }),
        None => Err(format!("timed out after {}s", dur.as_secs_f64())),
    }
}

fn valid_node_alias(node: &str) -> bool {
    let mut chars = node.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    node.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Why [`alias_argv`] built no command: the SSH program is not there, or the node or a word is not one it may carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AliasRefused {
    Unavailable(String),
    Invalid(String),
}

impl std::fmt::Display for AliasRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { AliasRefused::Unavailable(why) | AliasRefused::Invalid(why) => f.write_str(why) }
    }
}

pub(crate) fn alias_argv(ssh: &str, node: &str, words: &[String], allow_empty: bool) -> Result<Vec<String>, AliasRefused> {
    let prog = which(ssh).ok_or_else(|| AliasRefused::Unavailable(format!("{ssh:?} is not on PATH; set seats.node_census_ssh")))?;
    if !valid_node_alias(node) {
        return Err(AliasRefused::Invalid("node must be an SSH host alias, not options or shell text".to_owned()));
    }
    if words.iter().any(|w| (!allow_empty && w.is_empty()) || w.contains('\0')) {
        return Err(AliasRefused::Invalid("remote command words are invalid".to_owned()));
    }
    let joined = words.iter().map(|w| shlex_quote(w)).collect::<Vec<_>>().join(" ");
    Ok(vec![
        prog.to_string_lossy().into_owned(),
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=yes".to_owned(),
        "--".to_owned(),
        node.to_owned(),
        joined,
    ])
}

/// How one [`alias_command`] run failed before it answered: it did not answer within its cap (its outcome is UNKNOWN, a
/// lost answer can mean the node acted), it did not start, or it said more than its byte bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AliasRun {
    TimedOut,
    Os(String),
    Oversize,
}

pub(crate) fn alias_command(argv: &[String], cap: f64, limit: usize) -> Result<(Option<i32>, Vec<u8>), AliasRun> {
    let Some((prog, rest)) = argv.split_first() else { return Err(AliasRun::Os("no command".to_owned())) };
    let mut cmd = std::process::Command::new(prog);
    cmd.args(rest).current_dir("/");
    let got = fleetd_infra::child::capped(&mut cmd, None, safe_duration_secs(cap, 0.0), limit.saturating_add(1)).map_err(|e| AliasRun::Os(e.to_string()))?;
    let Some(status) = got.status else { return Err(AliasRun::TimedOut) };
    if got.out.len() > limit {
        return Err(AliasRun::Oversize);
    }
    Ok((status.code(), got.out))
}

pub mod orca {
    use super::*;
    use crate::clock::{self, SharedClock};

    mod fit;
    mod groups;
    mod notes;
    mod samepane;
    mod waiting;
    pub use waiting::{address_by_pane, waiting_from};

    /// The longest frame line a runtime may send (16 MiB), node_runner's `WATCH_LINE_MAX_BYTES`: one JSON frame of
    /// Orca's runtime is far under it, and a longer line is refused rather than held in memory.
    const RUNTIME_LINE_MAX_BYTES: usize = 16 * 1024 * 1024;

    /// Read one `\n`-terminated line into `raw`, at most `max_bytes` (the bounded reader node_runner uses for its
    /// watch lines): false at EOF with nothing read. A line past the bound is an InvalidData error, never a truncation.
    fn read_frame_line_bounded(reader: &mut impl std::io::BufRead, raw: &mut Vec<u8>, max_bytes: usize) -> std::io::Result<bool> {
        raw.clear();
        loop {
            let avail = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if avail.is_empty() {
                return Ok(!raw.is_empty());
            }
            let remaining = max_bytes.saturating_sub(raw.len());
            let chunk = &avail[..avail.len().min(remaining)];
            let newline = chunk.iter().position(|&b| b == b'\n');
            if newline.is_none() && avail.len() > remaining {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("frame line exceeds {max_bytes} bytes")));
            }
            let take = newline.map_or(chunk.len(), |i| i + 1);
            raw.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            if newline.is_some() {
                return Ok(true);
            }
        }
    }

    /// The CLI effect seam. Injected runners receive the same argv, cwd and timeout as the CLI;
    /// runtime-backed CLI shortcuts are disabled so a fixture call cannot escape to a live socket.
    /// `seats.orca_retry_wait_submit_s`'s shipped value, used when the knob does not read.
    const RETRY_WAIT_SUBMIT_S_DEFAULT: f64 = 5.0;
    /// `seats.orca_wait_submit_s`'s shipped value, used when the knob does not read.
    const WAIT_SUBMIT_S_DEFAULT: u64 = 3;

    pub trait Runner: Send + Sync {
        fn run(&self, exe: &str, args: &[&str], cwd: Option<&str>, cap: f64) -> Result<std::process::Output, String>;
    }

    /// The program a bare `orca` (the shipped `seats.orca_exe`) means: the IDE's own `~/.local/bin/orca-ide`, then `orca-ide`
    /// on PATH, then `orca` on PATH unless that is GNOME's screen reader. A stock Ubuntu desktop has the screen reader under
    /// the same name, and it takes words it does not know as a plain start: it would read the person's screen aloud. Any
    /// other word is the person's own choice and stands as it is.
    pub fn program(exe: &str) -> Result<String, HostError> {
        program_in(&expand_home("~/.local/bin/orca-ide"), std::env::var_os("PATH").as_deref(), exe)
    }

    /// [`program`] over a given registered launcher and PATH.
    pub fn program_in(registered: &str, path: Option<&std::ffi::OsStr>, exe: &str) -> Result<String, HostError> {
        if !matches!(exe.trim(), "" | "orca") {
            return Ok(exe.to_owned());
        }
        let found = [registered, "orca-ide", "orca"].iter().find_map(|name| which_on(path, name));
        let Some(found) = found else {
            return Err(HostError::unreadable("no Orca IDE on this machine: neither orca-ide nor orca is on PATH"));
        };
        // Both of the IDE's launchers are shell scripts or programs; the screen reader is a Python script.
        // The IDE installs its command as a link, and read_head follows none.
        let head = std::fs::canonicalize(&found).and_then(|real| fleetd_infra::fs::read_head(&real, 256)).map_err(|e| HostError::unreadable(format!("{} does not read: {e}", found.display())))?;
        let first = String::from_utf8_lossy(head.split(|b| *b == b'\n').next().unwrap_or_default()).into_owned();
        if first.starts_with("#!") && first.contains("python") {
            return Err(HostError::unreadable(format!("{} is GNOME's screen reader, not the Orca IDE: set seats.orca_exe to the IDE's own program", found.display())));
        }
        Ok(found.to_string_lossy().into_owned())
    }

    struct CliRunner;
    impl Runner for CliRunner {
        fn run(&self, exe: &str, args: &[&str], cwd: Option<&str>, cap: f64) -> Result<std::process::Output, String> {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            if let Some(cwd) = cwd { cmd.current_dir(cwd); }
            run_capped(&mut cmd, cap)
        }
    }

    /// Fleet's plugin that tells Orca's window a seat's state ([`PaneHost::status_plugin`]): plugins/fleet-orca-status.
    pub const STATUS_PLUGIN: &str = "fleet-orca-status";

    /// The Orca adapter. Programme path, timeouts and the placement order all come from settings.
    pub struct Orca {
        exe: String,
        host_timeout_s: f64,
        place_order: Vec<String>,
        pane_folder: String,
        user_data: String,
        pty_start_slack_s: f64,
        daemon_log_read_bytes: u64,
        /// `seats.orca_leaders_max`: the most ptys the leader map holds per daemon log.
        leaders_max: usize,
        /// `seats.screen_suggestion_hints`, one `(cli, hint)` per word: the footer text a CLI draws only while its
        /// composer shows its own autocomplete suggestion ([`screen_draft`]).
        suggestion_hints: Vec<(String, String)>,
        proc_root: std::path::PathBuf,
        /// The clock a pane's quiet time is read against (the real one unless injected).
        clock: SharedClock,
        /// Per-handle tab proof recorded by `start` (`"tab"`, `"orphan"`, `"unknown"`).
        mounts: std::sync::Mutex<BTreeMap<String, String>>,
        /// Per handle, where `start` put it ([`PaneHost::landed`]).
        landings: std::sync::Mutex<BTreeMap<String, Landed>>,
        /// How a seat started again gets its old pane back.
        same_pane: samepane::SamePane,
        /// `seats.orca_pane_min_cols`: a pane a start made narrower is given a readable grid ([`fit`]).
        fit: fit::Fit,
        /// How old a held screen [`PaneHost::tail_held`] may answer from (default 60 s; 0 reads every time).
        pane_tail_ttl_s: f64,
        /// `seats.pane_tail_cache_entries`: how many panes' screens the process's screen cache holds.
        screen_entries: usize,
        /// `seats.orca_cli_spawn_alarm_per_min`: CLI spawns in one minute past which the adapter logs an alarm (0 never).
        spawn_alarm_per_min: u64,
        /// `seats.orca_retry_wait_submit_s`: the `--wait-submit` a send carries when it reissues a request Orca named for a
        /// retry (`terminal_handle_stale` with `--retry-request <id>`, [`PaneHost::send`]).
        retry_wait_submit_s: f64,
        /// `seats.orca_wait_submit_s`: the `--wait-submit` every line typed with its Enter carries ([`PaneHost::send_submit`]),
        /// whole seconds as the CLI takes them; 0 asks no receipt.
        wait_submit_s: u64,
        /// `fleetd.request_spawn`, the request-path spawn kill switch, scoped to a LOCAL pane read or list the runtime
        /// socket carries ([`spawn_guarded`]) when no runtime answers (none here, or a dead socket): on (shipped), that
        /// call is refused ([`REQUEST_SPAWN_REFUSED`]), never answered by a CLI process; off (the rollback), the CLI
        /// answers it. Still spawning by design: an older local socket that answers only a stream, and remote calls.
        request_spawn_guard: bool,
        runner: Option<std::sync::Arc<dyn Runner>>,
    }

    impl Orca {
        pub fn new(settings: &dyn Settings) -> Result<Self, HostError> {
            Self::new_with_runner(settings, None)
        }

        /// Build through the same settings reader with an optional CLI effect runner.
        /// An injected runner disables runtime shortcuts; `None` retains the live adapter.
        pub fn new_with_runner(settings: &dyn Settings, runner: Option<std::sync::Arc<dyn Runner>>) -> Result<Self, HostError> {
            Ok(Self {
                exe: settings.text("seats.orca_exe")?,
                host_timeout_s: settings.number("seats.host_timeout_s")?,
                place_order: settings.words("seats.orca_place_order")?,
                pane_folder: settings.text("seats.orca_pane_folder")?,
                user_data: settings.text("seats.orca_user_data")?,
                pty_start_slack_s: leaders::PTY_START_SLACK_S_DEFAULT,
                daemon_log_read_bytes: leaders::DAEMON_LOG_READ_BYTES_DEFAULT,
                leaders_max: leaders::LEADERS_MAX_DEFAULT,
                suggestion_hints: suggestion_hints(),
                proc_root: std::path::PathBuf::from(crate::sessions::DEFAULT_PROC_ROOT),
                clock: clock::system(),
                mounts: std::sync::Mutex::new(BTreeMap::new()),
                landings: std::sync::Mutex::new(BTreeMap::new()),
                same_pane: samepane::SamePane::read(settings),
                fit: fit::Fit::read(settings),
                pane_tail_ttl_s: settings.pane_tail_ttl_s().max(0.0),
                screen_entries: super::tail_cache_entries(settings)?,
                spawn_alarm_per_min: SPAWN_ALARM_PER_MIN_DEFAULT,
                retry_wait_submit_s: RETRY_WAIT_SUBMIT_S_DEFAULT,
                wait_submit_s: WAIT_SUBMIT_S_DEFAULT,
                // Every real layer resolves the catalog's shipped `true` (a duty reads the same catalog); a stub
                // that cannot name the key keeps the CLI fallback it was written against.
                request_spawn_guard: fleetd_infra::settings_read::off_if_unread(settings.flag("fleetd.request_spawn").ok()),
                runner,
            })
        }

        /// Orca's daemon log (`<seats.orca_user_data>/logs/daemon.log`), whose `session-created` lines name each pty's
        /// leader ([`leaders`]). None when no user-data dir is configured: an empty setting is UNKNOWN, never a path joined
        /// onto nothing.
        pub fn daemon_log(&self) -> Option<std::path::PathBuf> {
            self.user_data_root().map(|root| leaders::daemon_log(&root))
        }

        /// The configured user-data dir, home-expanded; None when the setting is empty.
        fn user_data_root(&self) -> Option<String> {
            Some(self.user_data.trim()).filter(|s| !s.is_empty()).map(expand_home)
        }

        /// The pane folder the `folder` rung files under (`seats.orca_pane_folder`).
        pub fn pane_folder(&self) -> &str {
            &self.pane_folder
        }

        /// The placement order this adapter reads NOW (`seats.orca_place_order` captured at build).
        pub fn order(&self) -> &[String] {
            &self.place_order
        }

        pub fn runtime_path(&self) -> Option<std::path::PathBuf> {
            self.user_data_root().map(|root| std::path::Path::new(root.trim_end_matches('/')).join("orca-runtime.json"))
        }

        /// The metadata a socket call goes through: the configured one, else the one Orca's own CLI reads
        /// ([`cli_runtime_path`]), so a read goes to the very runtime the CLI would have asked.
        fn metadata_path(&self) -> std::path::PathBuf {
            self.runtime_path().unwrap_or_else(cli_runtime_path)
        }

        fn cap(&self, timeout: Option<f64>) -> f64 {
            match timeout {
                None => self.host_timeout_s,
                Some(t) => t.max(0.0).min(self.host_timeout_s),
            }
        }

        /// With no user-data dir configured it is the metadata Orca's own CLI reads ([`Orca::metadata_path`]).
        fn runtime(&self) -> Option<std::path::PathBuf> {
            let remote = REMOTE_ENV.iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
            let path = self.metadata_path();
            (self.runner.is_none() && !remote && path.is_file()).then_some(path)
        }

        /// This Orca's name in the process's screen cache: its launcher and its runtime metadata.
        fn screen_key(&self) -> String {
            format!("{}\u{0}{}", self.exe, self.metadata_path().display())
        }

        /// The pane's `terminal read --screen` reply: the process's held one when it is younger than `max_age_s`, else
        /// read now and held for the next caller. Every tick, pass and verb builds its own adapter (`host_of`, `detect`),
        /// so the cache is the process's, not this adapter's ([`SCREENS`]). A read that began before a write into any
        /// pane is not held.
        fn screen(&self, handle: &str, max_age_s: f64) -> Result<serde_json::Value, HostError> {
            let key = (self.screen_key(), handle.to_owned());
            let now = self.clock.now();
            let epoch = {
                let held = screens();
                if max_age_s > 0.0 {
                    if let Some((_, reply)) = held.held.get(&key).filter(|(at, _)| *at <= now && now - *at < max_age_s) {
                        SCREEN_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Ok(reply.clone());
                    }
                }
                held.epochs.get(&key.0).copied().unwrap_or(0)
            };
            let reply = self.call(&["terminal", "read", "--terminal", handle, "--screen"], None)?;
            let mut held = screens();
            if held.epochs.get(&key.0).copied().unwrap_or(0) == epoch && self.screen_entries > 0 {
                held.held.insert(key, (now, reply.clone()));
                while held.held.len() > self.screen_entries {
                    let Some(oldest) = held.held.iter().min_by(|a, b| a.1 .0.total_cmp(&b.1 .0)).map(|(k, _)| k.clone()) else { break };
                    held.held.remove(&oldest);
                }
            }
            Ok(reply)
        }

        /// One Orca call: over the running Orca's runtime socket where it carries the verb the same way ([`runtime_request`], [`over_socket`]: a named pane's read, send, close and switch, and a list), else over its CLI (`--json`), unless `fleetd.request_spawn` refuses the process ([`spawn_guarded`]): the reply's `result` object, or the reason it did not read.
        fn call(&self, args: &[&str], timeout: Option<f64>) -> Result<serde_json::Value, HostError> {
            self.call_in(args, timeout, None)
        }

        fn call_in(&self, args: &[&str], timeout: Option<f64>, cwd: Option<&str>) -> Result<serde_json::Value, HostError> {
            if !matches!(args, ["terminal", "read" | "list", ..] | ["account", ..]) && args.first() == Some(&"terminal") {
                // A write into a pane (send, close, switch, create, a title): no screen read before it is served after it.
                forget_screens(&self.screen_key(), flag_value(args, "--terminal"));
            }
            let label = format!("orca {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "));
            // Why the socket did not carry the call, and whether it answered only in a shape the CLI must re-ask.
            let mut stream_only = false;
            let mut unanswered = String::from("no running Orca's runtime socket answers here");
            if let (Some(runtime), Some((method, params))) = (self.runtime(), runtime_request(args)) {
                match over_socket(&runtime, method, params, self.cap(timeout).max(0.1)) {
                    Socket::Answered(answer) => {
                        RUNTIME_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        note_verb(&label, false);
                        return answer;
                    }
                    // An older host answered a screen read with its stream: its CLI asks it the way it understands.
                    Socket::StreamOnly => stream_only = true,
                    // No runtime answers here (stale metadata, a closed socket): the CLI carries it, unless the switch
                    // refuses the process below.
                    Socket::Unanswered(why) => unanswered = format!("Orca's runtime socket did not answer ({why})"),
                }
            }
            if self.runner.is_none() && self.request_spawn_guard && !stream_only && spawn_guarded(args) {
                SPAWNS_REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(HostError::coded(
                    format!("{label}: {unanswered}, and fleetd.request_spawn keeps a pane read or list from starting the Orca CLI"),
                    REQUEST_SPAWN_REFUSED,
                ));
            }
            // An injected runner starts nothing, so it is handed the word as it stands.
            let exe = if self.runner.is_none() { program(&self.exe).map_err(|e| HostError::unreadable(format!("{label}: {e}")))? } else { self.exe.clone() };
            if self.runner.is_none() { note_spawn(&label, self.spawn_alarm_per_min); }
            let mut argv = args.to_vec();
            argv.push("--json");
            let runner: &dyn Runner = self.runner.as_deref().unwrap_or(&CliRunner);
            let output = runner.run(&exe, &argv, cwd, self.cap(timeout)).map_err(|why| HostError::unreadable(format!("{label}: {why}")))?;
            let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            let parsed: Option<serde_json::Value> = serde_json::from_str(stdout.trim()).ok();
            if let Some(reply) = parsed.as_ref().and_then(|v| v.as_object()) {
                if reply.get("ok") == Some(&serde_json::Value::Bool(false)) || reply.get("error").is_some_and(|e| !e.is_null()) {
                    let err = reply.get("error");
                    let msg = err.and_then(|e| e.get("message")).and_then(|m| m.as_str()).map(str::to_owned).unwrap_or_else(|| {
                        if output.status.code().unwrap_or(0) != 0 { failed(output.status.code().unwrap_or(-1), &stderr_or(&stdout, &stderr)) } else { "error reply".to_owned() }
                    });
                    return Err(match err.and_then(|e| e.get("code")).and_then(|c| c.as_str()) {
                        Some(code) => HostError::coded(format!("{label}: {msg}"), code),
                        None => HostError::refused(format!("{label}: {msg}")),
                    });
                }
            }
            if output.status.code() != Some(0) {
                return Err(HostError::unreadable(format!("{label}: {}", failed(output.status.code().unwrap_or(-1), &stderr_or(&stdout, &stderr)))));
            }
            match parsed {
                Some(serde_json::Value::Object(mut obj)) => Ok(obj.remove("result").filter(|r| r.is_object()).unwrap_or(serde_json::Value::Object(Default::default()))),
                _ => Err(HostError::unreadable(format!("{label}: unparseable JSON reply"))),
            }
        }

        fn read_draft(&self, handle: &str) -> Draft {
            // Read now, always: this is the composer guard a send decides on. The read is kept for a later look.
            let shown = self.screen(handle, 0.0)?;
            Ok(draft_from_read(&shown, &self.suggestion_hints))
        }

        /// `accounts.list` over the running Orca's runtime socket only (never spawns the Electron CLI).
        /// Returns `None` when no runtime socket metadata exists here.
        pub fn runtime_account_list(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
            let runtime = self.runtime()?;
            let mut params = serde_json::json!({"refreshUsage": false});
            if refresh {
                params["refreshStaleUsage"] = serde_json::Value::Bool(true);
            }
            let answer = runtime_call(&runtime, "accounts.list", Some(params), self.cap(timeout).max(0.1));
            if answer.is_ok() {
                RUNTIME_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                note_verb("orca account list", false);
            }
            Some(answer)
        }

        /// Ask the running Orca to read the usage of the Claude accounts no pane uses. In 1.4.316 `refreshStaleUsage` did
        /// that too; 1.4.322 does it only when the provider is named (both know the name). Its list
        /// lives in the window's memory: unasked, it is empty after every Orca restart, and an account switch at a wall
        /// would pick blind. A refusal here costs nothing else: the list read after it still answers.
        fn ask_resting_claude(&self, timeout: Option<f64>) {
            if let Some(runtime) = self.runtime() {
                let params = serde_json::json!({"refreshUsage": false, "refreshProvider": "claude"});
                let _ = runtime_call(&runtime, "accounts.list", Some(params), self.cap(timeout).max(0.1));
            }
        }

        /// What `orca account list --json` prints, over the runtime socket only. That command joins two answers: the
        /// `accounts.list` snapshot, which carries every usage reading, and `accounts.antigravityList`, the Antigravity
        /// accounts of their own native vault, as `antigravity`. Either one refused is an `Err` (the CLI then says why),
        /// never a list with its Antigravity accounts missing.
        pub fn runtime_account_list_joined(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
            let runtime = self.runtime()?;
            let mut reply = match self.runtime_account_list(timeout, refresh)? {
                Ok(reply) => reply,
                refused => return Some(refused),
            };
            let target = serde_json::json!({"runtime": "host"});
            match runtime_call(&runtime, "accounts.antigravityList", Some(target), self.cap(timeout).max(0.1)) {
                Ok(antigravity) => reply["antigravity"] = antigravity,
                refused => return Some(refused),
            }
            RUNTIME_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(Ok(reply))
        }

        fn account_list(&self, timeout: Option<f64>, refresh: bool) -> Result<serde_json::Value, HostError> {
            if let Some(answer) = self.runtime_account_list(timeout, refresh) {
                return answer;
            }
            if !refresh {
                return Err(HostError::refused(
                    "orca account list: --no-refresh-stale needs the running Orca's runtime socket, and none answers here",
                ));
            }
            self.call(&["account", "list"], timeout)
        }

        pub fn claude_accounts(&self) -> Result<Vec<super::ratelimits::ClaudeAccount>, HostError> {
            self.account_list(None, true).map(|reply| super::ratelimits::claude_accounts(&reply))
        }

        fn send_reply(&self, handle: &str, text: &str, enter: bool, wait: Option<&str>) -> Result<serde_json::Value, HostError> {
            let mut args = vec!["terminal", "send", "--terminal", handle, "--text", text];
            if enter {
                args.push("--enter");
            }
            if let Some(wait) = wait {
                args.extend(["--wait-submit", wait]);
            }
            // ORCA NAMES ITS OWN RETRY. After an ambiguous transport failure the same command is reissued ONCE in that form;
            // Orca replays the request's own result and never types it twice.
            match self.call(&args, None) {
                Err(err) if err.code() == Some("terminal_handle_stale") => {
                    let Some(id) = retry_request_id(&err.to_string()) else { return Err(err) };
                    let retry_wait = format!("{}", self.retry_wait_submit_s);
                    args.extend(["--retry-request", id.as_str()]);
                    if wait.is_none() {
                        args.extend(["--wait-submit", retry_wait.as_str()]);
                    }
                    self.call(&args, None).map_err(|again| HostError::coded(format!("{err}; reissued with --retry-request {id}: {again}"), again.code().unwrap_or("terminal_handle_stale")))
                }
                other => other,
            }
        }

        pub fn switch_ready(&self) -> (bool, String) {
            match switch_policy(&std::path::PathBuf::from(expand_home(&self.user_data))) {
                Ok(v) if v == SWITCH_KEEPS => (true, format!("Orca's {SWITCH_SETTING} is {SWITCH_KEEPS}")),
                Ok(v) => (false, format!("Orca stores {SWITCH_SETTING}={v:?}")),
                Err(why) => (false, why),
            }
        }

        pub fn select_claude_account(&self, account_id: &str, switch_guard: &str, remote_env: Option<&str>, on_exposure: Option<&mut dyn FnMut(&str)>) -> Result<serde_json::Value, HostError> {
            if account_id.is_empty() { return Err(HostError::refused("orca account select: no account id")); }
            let remote = remote_env.map(str::to_owned).or_else(|| REMOTE_ENV.iter().find(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty())).map(|k| (*k).to_owned()));
            if let Some(names) = remote.filter(|s| !s.is_empty()) {
                return Err(HostError::coded(format!("orca account select refused before the switch: remote Orca env ({names})"), "running_sessions_unproven"));
            }
            let (ready, why) = self.switch_ready();
            if !ready && switch_guard != "warn" {
                return Err(HostError::coded(format!("orca account select refused before the switch: {why}"), "running_sessions_not_kept"));
            }
            let mut target_id = account_id.to_owned();
            let resolved_address = super::ratelimits::clean_email(&serde_json::Value::String(account_id.to_owned()));
            if let Some(ref address) = resolved_address {
                let reply = self.account_list(None, true)?;
                let accounts = super::ratelimits::claude_accounts(&reply);
                let chosen = super::ratelimits::pick_claude_account_for_address(&accounts, address)
                    .map_err(|why| HostError::coded(format!("orca account select refused before the switch: {why}"), "account_not_readable"))?;
                target_id = chosen.id;
            }
            if !ready {
                if let Some(cb) = on_exposure { cb(&why); }
            }
            let mut res = runtime_call(&self.metadata_path(), "accounts.selectClaude", Some(select_claude_params(&target_id)), self.host_timeout_s)?;
            if resolved_address.is_some() {
                if let Some(obj) = res.as_object_mut() {
                    if obj.get("selectedAccountId").and_then(serde_json::Value::as_str).is_none_or(str::is_empty) {
                        obj.insert("selectedAccountId".to_owned(), serde_json::Value::String(target_id));
                    }
                }
            }
            Ok(res)
        }
        /// [`Orca::list`] projects a display row, and its boolean `parked` is fit for status, never for
        /// relaxing a safety read. This fresh raw `terminal list --include-visual-layouts` instead proves,
        /// for exactly ONE row naming `handle`:
        /// - `Some(true)` only when `connected` is true, `orphaned` is true, and `recordedPaneKey` is a
        ///   non-empty string (a connected saved tab no window mounts);
        /// - `Some(false)` when the raw row proves the tab IS mounted (`connected` true, not orphaned);
        /// - `None` when the pane is absent or named twice, a field is missing or not a boolean, the
        ///   `terminals` reply is not an array, or the call fails: an unread or malformed fact is NOT
        ///   proof, and the caller keeps its original protection.
        pub fn strict_parked(&self, handle: &str) -> Option<bool> {
            let reply = self.call(&["terminal", "list", "--include-visual-layouts"], None).ok()?;
            strict_parked_from_reply(&reply, handle)
        }
    }

    pub const ACCOUNT_LAYOUTS: [(&str, &str); 2] = [("claude-profiles", "home"), ("claude-accounts", "auth")];
    pub const SWITCH_SETTING: &str = "claudeAccountSwitchRunningSessions";
    pub const SWITCH_KEEPS: &str = "keep";
    pub const PROFILE_INDEX: &str = "orca-profile-index.json";
    pub const PROFILE_STORE: &str = "profile-state.db";
    const REMOTE_ENV: [&str; 2] = ["ORCA_ENVIRONMENT", "ORCA_PAIRING_CODE"];
    /// The code of a call `fleetd.request_spawn` kept from starting the CLI.
    pub const REQUEST_SPAWN_REFUSED: &str = "request_spawn_refused";
    /// The verbs the CLI still carries alone, which `fleetd.request_spawn` never refuses: a send (its prompt delivery and surface proof), a create, a close, a switch, the two titles, and the account verbs (`account list` refreshing stale usage with no runtime here; `account select` is the autoswitch door).
    pub const CLI_ONLY_VERBS: [(&str, &str); 8] = [
        ("terminal", "send"),
        ("terminal", "create"),
        ("terminal", "close"),
        ("terminal", "switch"),
        ("terminal", "rename"),
        ("terminal", "set-pane-title"),
        ("account", "list"),
        ("account", "select"),
    ];

    /// Whether `fleetd.request_spawn` refuses the CLI for this call: one the runtime socket carries ([`runtime_request`]:
    /// a named pane's read, a list) whose verb is not CLI-only, on this machine's own Orca (a remote Orca has no local
    /// socket, so its CLI is the only path).
    fn spawn_guarded(args: &[&str]) -> bool {
        let verb = (args.first().copied().unwrap_or_default(), args.get(1).copied().unwrap_or_default());
        let remote = REMOTE_ENV.iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
        !remote && runtime_request(args).is_some() && !CLI_ONLY_VERBS.contains(&verb)
    }

    pub fn select_claude_params(account_id: &str) -> serde_json::Value {
        serde_json::json!({"accountId": account_id, "movesRunningSessions": true})
    }

    /// `Some(true)` only for exactly ONE row naming `handle` that is `connected`, `orphaned` and
    /// `recordedPaneKey` non-empty (a connected saved tab no window mounts); `Some(false)` when that
    /// one row proves the tab IS mounted; `None` — absent, duplicated, malformed or unread evidence —
    /// is NOT proof, and the caller keeps its original protection.
    pub fn strict_parked_from_reply(reply: &serde_json::Value, handle: &str) -> Option<bool> {
        let rows = reply.get("terminals").and_then(|v| v.as_array())?;
        let mut found = rows
            .iter()
            .filter(|row| row.get("handle").and_then(|v| v.as_str()) == Some(handle));
        let row = found.next()?;
        if found.next().is_some() {
            // A duplicate handle names no one pane: never proof.
            return None;
        }
        let connected = row.get("connected").and_then(|v| v.as_bool())?;
        let orphaned = row.get("orphaned").and_then(|v| v.as_bool())?;
        if connected && orphaned {
            // A connected saved tab no window mounts: proven parked only when it still NAMES that tab.
            match row.get("recordedPaneKey").and_then(|v| v.as_str()) {
                Some(key) if !key.is_empty() => Some(true),
                _ => None,
            }
        } else {
            // The raw row proves the tab mounted (or the pane gone): not a parked target.
            Some(false)
        }
    }

    fn cli_runtime_path() -> std::path::PathBuf {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
        let root = env("ORCA_USER_DATA_PATH")
            .or_else(|| env("XDG_CONFIG_HOME").map(|x| x.join("orca")))
            .or_else(|| env("HOME").map(|h| h.join(".config/orca")))
            .unwrap_or_default();
        root.join("orca-runtime.json")
    }

    /// The last `lines` of a `terminal read --screen` reply's `terminal.tail`, one per line.
    fn screen_tail(shown: &serde_json::Value, lines: usize) -> String {
        let tail = shown.get("terminal").and_then(|t| t.get("tail")).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let take = tail.len().saturating_sub(lines);
        let kept: Vec<String> = tail[take..].iter().map(|line| line.as_str().map(str::to_owned).unwrap_or_else(|| line.to_string())).collect();
        kept.join("\n")
    }

    /// [`screen_tail`] as the pane's screen now. With no program under a pane, Orca 1.4.322 answers `screen-unavailable`
    /// with the text it saved before (`status` `unknown`, as after a restart of the box): that is no screen. A `running`
    /// pane whose rendered screen has no lines answers `screen-unavailable` too, with its stream's text, and an `exited`
    /// one with the last words of the program it watched end: both stand.
    fn tail_now(shown: &serde_json::Value, lines: usize) -> Result<String, HostError> {
        let said = |key: &str| shown.get("terminal").and_then(|t| t.get(key)).and_then(|v| v.as_str());
        if said("source") == Some("screen-unavailable") && said("status") == Some("unknown") {
            return Err(HostError::unreadable("its program is gone; what Orca shows is saved text"));
        }
        Ok(screen_tail(shown, lines))
    }

    pub fn runtime_request(args: &[&str]) -> Option<(&'static str, serde_json::Value)> {
        match args {
            ["terminal", "send", rest @ ..] => {
                let (mut handle, mut text, mut enter, mut wait) = (None, None, false, None);
                let mut it = rest.iter();
                while let Some(flag) = it.next() {
                    match *flag {
                        "--terminal" if handle.is_none() => handle = Some(*it.next()?),
                        "--text" if text.is_none() => text = Some(*it.next()?),
                        "--enter" if !enter => enter = true,
                        // The CLI's `--wait-submit <seconds>` is the runtime's `waitSubmitMs` (terminal-send.ts).
                        "--wait-submit" if wait.is_none() => wait = Some(it.next()?.parse::<u64>().ok().filter(|s| *s > 0 && *s <= 3600)?),
                        _ => return None,
                    }
                }
                let mut params = serde_json::json!({"terminal": handle.filter(|h| !h.is_empty())?, "enter": enter, "interrupt": false});
                if let Some(text) = text {
                    params["text"] = serde_json::Value::from(text);
                }
                if enter && text.is_some_and(|t| !t.is_empty()) {
                    params["agentPrompt"] = serde_json::Value::Bool(true);
                }
                if let Some(wait) = wait {
                    params["waitSubmitMs"] = serde_json::Value::from(wait * 1000);
                }
                params["client"] = serde_json::json!({"id": "orca-cli", "type": "desktop"});
                Some(("terminal.send", params))
            }
            ["terminal", "close", "--terminal", handle] if !handle.is_empty() => Some(("terminal.close", serde_json::json!({"terminal": handle}))),
            ["terminal", "switch", "--terminal", handle] if !handle.is_empty() => {
                Some(("terminal.focus", serde_json::json!({"terminal": handle, "navigation": "host"})))
            }
            ["terminal", "read", rest @ ..] => {
                let (mut handle, mut screen) = (None, false);
                let mut it = rest.iter();
                while let Some(flag) = it.next() {
                    match *flag {
                        "--terminal" if handle.is_none() => handle = Some(*it.next()?),
                        "--screen" if !screen => screen = true,
                        _ => return None,
                    }
                }
                let mut params = serde_json::json!({"terminal": handle.filter(|h| !h.is_empty())?});
                if screen {
                    params["screen"] = serde_json::Value::Bool(true);
                }
                Some(("terminal.read", params))
            }
            ["terminal", "list", rest @ ..] => {
                let layouts = match rest {
                    [] => false,
                    ["--include-visual-layouts"] => true,
                    _ => return None,
                };
                Some(("terminal.list", serde_json::json!({"includeVisualLayouts": layouts})))
            }
            _ => None,
        }
    }

    /// The request id Orca names for a retry (`--retry-request <id>` in its refusal), when it names one.
    pub fn retry_request_id(said: &str) -> Option<String> {
        let rest = said.split("--retry-request").nth(1)?.trim_start();
        let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        (!id.is_empty()).then_some(id)
    }

    /// The word after `flag` in `args`, when it names one.
    fn flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
        args.iter().position(|a| *a == flag).and_then(|i| args.get(i + 1)).copied()
    }

    /// The process's screen cache: each pane's last `terminal read --screen` reply with the clock it was read at, keyed
    /// by the Orca it came from and the pane's handle. An Orca's epoch moves on every write into one of its panes, so a
    /// read in flight across a write is never held.
    struct Screens {
        held: BTreeMap<(String, String), (f64, serde_json::Value)>,
        epochs: BTreeMap<String, u64>,
    }

    static SCREENS: std::sync::Mutex<Screens> = std::sync::Mutex::new(Screens { held: BTreeMap::new(), epochs: BTreeMap::new() });

    fn screens() -> std::sync::MutexGuard<'static, Screens> {
        SCREENS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drop the held screen of `handle` (every pane of this Orca when the write names none) and move the epoch.
    fn forget_screens(key: &str, handle: Option<&str>) {
        let mut held = screens();
        let epoch = held.epochs.entry(key.to_owned()).or_insert(0);
        *epoch = epoch.wrapping_add(1);
        held.held.retain(|(k, h), _| k != key || handle.is_some_and(|want| want != h));
    }

    /// CLI processes this process started, calls the runtime socket answered instead, and screen reads the cache answered.
    static CLI_SPAWNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    /// Per verb (`terminal send`, `terminal read`, ...): calls the runtime socket answered, and CLI processes spawned.
    static VERBS: std::sync::Mutex<BTreeMap<String, [u64; 2]>> = std::sync::Mutex::new(BTreeMap::new());

    /// Count one call of `label` (`orca <verb>`) under its transport: the socket, or a CLI spawn.
    fn note_verb(label: &str, cli: bool) {
        let verb = label.strip_prefix("orca ").unwrap_or(label);
        let mut verbs = VERBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        verbs.entry(verb.to_owned()).or_insert([0, 0])[usize::from(cli)] += 1;
    }
    static RUNTIME_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static SCREEN_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    /// Calls `fleetd.request_spawn` kept from starting the CLI.
    static SPAWNS_REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    /// The epoch seconds of each CLI spawn in the last minute, and when the alarm last spoke.
    static SPAWN_WINDOW: std::sync::Mutex<(std::collections::VecDeque<f64>, f64)> = std::sync::Mutex::new((std::collections::VecDeque::new(), 0.0));
    /// `seats.orca_cli_spawn_alarm_per_min`'s default: one spawn per 10 s is the bar once reads go over the socket.
    pub const SPAWN_ALARM_PER_MIN_DEFAULT: u64 = 6;
    const SPAWN_WINDOW_S: f64 = 60.0;

    /// Count one CLI spawn; past `bar` spawns in the last minute, say so on stderr (the front's journal) at most once a
    /// minute, naming the verb that crossed it.
    fn note_spawn(label: &str, bar: u64) {
        CLI_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        note_verb(label, true);
        let now = crate::record::now_epoch();
        let mut window = SPAWN_WINDOW.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (times, last_alarm) = &mut *window;
        times.push_back(now);
        while times.front().is_some_and(|t| now - t >= SPAWN_WINDOW_S) || times.len() > 100_000 {
            times.pop_front();
        }
        if bar > 0 && times.len() as u64 > bar && now - *last_alarm >= SPAWN_WINDOW_S {
            *last_alarm = now;
            eprintln!(
                "fleetd-seats: orca CLI spawned {} times in the last minute, past seats.orca_cli_spawn_alarm_per_min {bar} (this one: {label}); each boots an Electron, where a read over Orca's runtime socket boots none",
                times.len()
            );
        }
    }

    /// The board's Orca transport counts (`ops.stats` `orca`): CLI spawns in all and in the last minute, runtime-socket
    /// calls, screen reads the process's cache answered, per verb (`by_verb`, so a send reads as socket calls against
    /// CLI spawns) which transport carried it, and CLI starts `fleetd.request_spawn` refused.
    pub fn spawn_report() -> serde_json::Value {
        let now = crate::record::now_epoch();
        let last_min = SPAWN_WINDOW.lock().map_or(0, |w| w.0.iter().filter(|t| now - **t < SPAWN_WINDOW_S).count());
        let by_verb: serde_json::Map<String, serde_json::Value> = VERBS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(verb, [socket, cli])| (verb.clone(), serde_json::json!({"socket": socket, "cli": cli})))
            .collect();
        serde_json::json!({
            "by_verb": by_verb,
            "cli_spawns": CLI_SPAWNS.load(std::sync::atomic::Ordering::Relaxed),
            "cli_spawns_last_min": last_min,
            "runtime_calls": RUNTIME_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            "screen_cache_hits": SCREEN_HITS.load(std::sync::atomic::Ordering::Relaxed),
            "request_spawns_refused": SPAWNS_REFUSED.load(std::sync::atomic::Ordering::Relaxed),
            "held_screens": screens().held.len(),
        })
    }

    pub fn switch_policy(user_data: &std::path::Path) -> Result<String, String> {
        let idx_path = user_data.join(PROFILE_INDEX);
        let idx: serde_json::Value = fleetd_infra::fs::read_regular(&idx_path).ok().and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| format!("Orca's profile index {} is unreadable", idx_path.display()))?;
        let profile = idx.get("activeProfileId").and_then(|v| v.as_str())
            .filter(|p| !p.is_empty() && p.as_bytes()[0].is_ascii_alphanumeric() && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
            .ok_or_else(|| "Orca's profile index names no usable active profile".to_owned())?;
        let store = user_data.join("profiles").join(profile).join(PROFILE_STORE);
        let auth_bytes = fleetd_infra::fs::read_regular(&std::path::PathBuf::from(format!("{}.authority", store.display())))
            .map_err(|_| format!("Orca's profile store {} names no authority", store.display()))?;
        let auth = String::from_utf8_lossy(&auth_bytes);
        if auth.trim() != "sqlite" { return Err(format!("Orca's profile store authority is {:?}, not sqlite", auth.trim())); }
        let conn = rusqlite::Connection::open_with_flags(&store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| format!("Orca's settings in {} are unreadable ({e})", store.display()))?;
        let payload: String = conn.query_row("SELECT payload FROM profile_state_documents WHERE domain = 'settings'", [], |r| r.get(0))
            .map_err(|e| format!("Orca's profile store {} holds no settings document ({e})", store.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&payload).map_err(|e| format!("Orca's settings unreadable ({e})"))?;
        match doc.as_object().and_then(|o| o.get(SWITCH_SETTING)) {
            None | Some(serde_json::Value::Null) => Err(format!("Orca stores no {SWITCH_SETTING}, which its window reads as restart")),
            Some(serde_json::Value::String(s)) => Ok(s.clone()),
            Some(other) => Err(format!("Orca's {SWITCH_SETTING} is not a word ({other})")),
        }
    }

    pub const PROMPT_DELIVERY: &str = "terminal.prompt-delivery.v1";
    pub const EXPECTED_SURFACE: &str = "terminal.expected-surface.v1";

    struct Failed {
        err: HostError,
        sent: bool,
        refused: bool,
    }

    impl Failed {
        fn unsent(why: String) -> Self {
            Failed { err: HostError::coded(why, "runtime_unavailable"), sent: false, refused: false }
        }
    }

    /// What `orca-runtime.json` names: the runtime's unix socket, its auth token and its id.
    struct RuntimeMeta {
        endpoint: String,
        token: String,
        runtime_id: Option<String>,
    }

    impl RuntimeMeta {
        /// Read the metadata at `path`.
        fn read(path: &std::path::Path) -> Result<Self, Failed> {
            use std::os::unix::fs::MetadataExt;
            let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| Failed::unsent(format!("Orca's runtime unreadable: {e}")))?;
            let meta: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| Failed::unsent(format!("Orca's runtime unreadable: {e}")))?;
            let endpoint = meta.get("transports").and_then(|v| v.as_array()).and_then(|a| a.iter().find(|t| t.get("kind").and_then(|k| k.as_str()) == Some("unix")).and_then(|t| t.get("endpoint").and_then(|e| e.as_str()))).filter(|s| !s.is_empty());
            let token = meta.get("authToken").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let (Some(endpoint), Some(token)) = (endpoint, token) else { return Err(Failed::unsent("Orca's runtime metadata names no unix socket or token".to_owned())); };
            let parent = std::path::Path::new(endpoint).parent().unwrap_or(std::path::Path::new("/"));
            let dir_meta = std::fs::metadata(parent).map_err(|e| Failed::unsent(format!("runtime socket dir unreadable: {e}")))?;
            if dir_meta.mode() & 0o022 != 0 || dir_meta.uid() != fleetd_infra::peer::effective_uid() {
                return Err(Failed::unsent(format!("Orca's runtime socket directory {} is not private to this user; its token is never sent there", parent.display())));
            }
            Ok(RuntimeMeta { endpoint: endpoint.to_owned(), token: token.to_owned(), runtime_id: meta.get("runtimeId").and_then(|v| v.as_str()).map(str::to_owned) })
        }

        /// One request on a fresh connection: `{...envelope, id, authToken, method, params}`, its reply's `result`.
        fn exchange(&self, method: &str, params: Option<serde_json::Value>, envelope: Option<serde_json::Value>, timeout_s: f64) -> Result<serde_json::Value, Failed> {
            use std::io::{BufReader, Write};
            use std::os::unix::net::UnixStream;
            let endpoint = self.endpoint.as_str();
            let mut stream = UnixStream::connect(endpoint).map_err(|e| Failed::unsent(format!("connect {endpoint}: {e}")))?;
            let dur = safe_duration_secs(timeout_s, 0.1);
            let (_r, _w) = (stream.set_read_timeout(Some(dur)), stream.set_write_timeout(Some(dur)));
            let rid = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0; 8]));
            let mut req = match envelope {
                Some(serde_json::Value::Object(fields)) => fields,
                _ => serde_json::Map::new(),
            };
            req.insert("id".into(), rid.clone().into());
            req.insert("authToken".into(), self.token.clone().into());
            req.insert("method".into(), method.into());
            if let Some(p) = params { req.insert("params".into(), p); }
            stream.write_all(format!("{}\n", serde_json::Value::Object(req)).as_bytes()).map_err(|e| Failed::unsent(format!("{method}: write failed: {e}")))?;
            // From here the request has left: a failure may follow a write the runtime already made.
            let sent = |err: HostError| Failed { err, sent: true, refused: false };
            let mut reader = BufReader::new(stream);
            // ONE deadline for the whole reply (audit 12): every read, keepalive and blank line counts against it, and
            // each read waits only what is left. A frame line is bounded (16 MiB, node_runner's WATCH_LINE_MAX_BYTES):
            // an unbounded read_line would let the runtime grow this process's memory with one line.
            let deadline = std::time::Instant::now() + dur;
            let mut raw: Vec<u8> = Vec::new();
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(sent(HostError::coded(format!("{method}: total deadline {dur:?} spent"), "runtime_timeout")));
                }
                let _ = reader.get_ref().set_read_timeout(Some(left));
                let read = read_frame_line_bounded(&mut reader, &mut raw, RUNTIME_LINE_MAX_BYTES).map_err(|e| {
                    // A line past the bound is a bad frame, never a timeout: the runtime answered, just too big.
                    let code = if e.kind() == std::io::ErrorKind::InvalidData { "invalid_runtime_response" } else { "runtime_timeout" };
                    sent(HostError::coded(format!("{method}: {e}"), code))
                })?;
                if !read { return Err(sent(HostError::coded(format!("{method}: runtime closed before replying"), "runtime_unavailable"))); }
                let line = String::from_utf8_lossy(&raw).into_owned();
                if line.trim().is_empty() { continue; }
                let frame: serde_json::Value = serde_json::from_str(&line).map_err(|_| sent(HostError::coded(format!("{method}: invalid frame"), "invalid_runtime_response")))?;
                let Some(obj) = frame.as_object() else { return Err(sent(HostError::coded(format!("{method}: invalid frame"), "invalid_runtime_response"))); };
                if obj.contains_key("_keepalive") { continue; }
                if obj.get("id").and_then(|v| v.as_str()) != Some(rid.as_str()) { return Err(sent(HostError::coded(format!("{method}: wrong request id"), "invalid_runtime_response"))); }
                if let (Some(want), Some(seen)) = (self.runtime_id.as_deref(), obj.get("_meta").and_then(|m| m.get("runtimeId")).and_then(|v| v.as_str())) {
                    if seen != want { return Err(sent(HostError::coded(format!("{method}: runtime changed in flight"), "runtime_unavailable"))); }
                }
                if obj.get("ok") != Some(&serde_json::Value::Bool(true)) {
                    let err = obj.get("error").and_then(|v| v.as_object());
                    let msg = err.and_then(|e| e.get("message")).and_then(|v| v.as_str()).unwrap_or("refused");
                    let err = match err.and_then(|e| e.get("code")).and_then(|v| v.as_str()) {
                        Some(c) => HostError::coded(format!("{method}: {msg}"), c),
                        None => HostError::refused(format!("{method}: {msg}")),
                    };
                    return Err(Failed { err, sent: true, refused: true });
                }
                return Ok(obj.get("result").filter(|v| v.is_object()).cloned().unwrap_or_else(|| serde_json::json!({})));
            }
        }
    }

    /// One request to the runtime `metadata_path` names: its reply's `result`, or why it did not answer.
    pub fn runtime_call(metadata_path: &std::path::Path, method: &str, params: Option<serde_json::Value>, timeout_s: f64) -> Result<serde_json::Value, HostError> {
        RuntimeMeta::read(metadata_path).and_then(|meta| meta.exchange(method, params, None, timeout_s)).map_err(|f| f.err)
    }

    static CAPABILITIES: std::sync::Mutex<BTreeMap<(std::path::PathBuf, String), Vec<String>>> = std::sync::Mutex::new(BTreeMap::new());

    fn capabilities(runtime: &std::path::Path, meta: &RuntimeMeta, timeout_s: f64) -> Result<Vec<String>, Failed> {
        let key = (runtime.to_path_buf(), meta.runtime_id.clone().unwrap_or_default());
        if let Some(caps) = CAPABILITIES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key) {
            return Ok(caps.clone());
        }
        let status = meta.exchange("status.get", None, None, timeout_s)?;
        let caps: Vec<String> = status.get("capabilities").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let mut held = CAPABILITIES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // An Orca restart names a new runtime id: the old one's answer goes with it.
        held.retain(|(path, _), _| path != runtime);
        held.insert(key, caps.clone());
        Ok(caps)
    }

    fn parked_surface(meta: &RuntimeMeta, handle: &str, timeout_s: f64) -> Result<Option<serde_json::Value>, Failed> {
        let reply = meta.exchange("terminal.list", Some(serde_json::json!({"includeVisualLayouts": false})), None, timeout_s)?;
        let rows: Vec<&serde_json::Value> = reply.get("terminals").and_then(|v| v.as_array()).map(|a| a.iter().filter(|r| r.get("handle").and_then(|h| h.as_str()) == Some(handle)).collect()).unwrap_or_default();
        let [row] = rows.as_slice() else { return Ok(None) };
        let yes = Some(&serde_json::Value::Bool(true));
        if row.get("connected") != yes || row.get("orphaned") != yes {
            return Ok(None);
        }
        let Some(pane_key) = row.get("recordedPaneKey").and_then(|v| v.as_str()).filter(|k| !k.is_empty()) else { return Ok(None) };
        let mut expect = serde_json::json!({"paneKey": pane_key, "parked": true});
        if let Some(incarnation) = row.get("incarnationId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            expect["incarnationId"] = serde_json::Value::from(incarnation);
        }
        Ok(Some(expect))
    }

    /// A durable prompt-delivery request id (a random UUID v4, as the CLI's `randomUUID`), or `None` when no randomness
    /// reads: the send then goes as to a host without prompt delivery, never under an id another send could share.
    fn request_uuid() -> Option<String> {
        let mut b = fleetd_infra::crypto::random_bytes::<16>().ok()?;
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let h = fleetd_infra::crypto::hex_encode(&b);
        Some(format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]))
    }

    pub(super) enum Socket {
        Answered(Result<serde_json::Value, HostError>),
        StreamOnly,
        Unanswered(String),
    }

    pub(super) fn over_socket(runtime: &std::path::Path, method: &str, mut params: serde_json::Value, timeout_s: f64) -> Socket {
        let idempotent = matches!(method, "terminal.read" | "terminal.list");
        let meta = match RuntimeMeta::read(runtime) {
            Ok(meta) => meta,
            Err(f) => return Socket::Unanswered(f.err.to_string()),
        };
        let mut envelope = None;
        if method == "terminal.send" {
            // Nothing is typed before the send itself, so a step here that no runtime answers leaves the send to the CLI.
            let caps = match capabilities(runtime, &meta, timeout_s) {
                Ok(caps) => caps,
                Err(f) if f.err.code() == Some("runtime_unavailable") => return Socket::Unanswered(f.err.to_string()),
                Err(f) => return Socket::Answered(Err(f.err)),
            };
            if caps.iter().any(|c| c == EXPECTED_SURFACE) {
                match parked_surface(&meta, params["terminal"].as_str().unwrap_or_default(), timeout_s) {
                    Ok(Some(expect)) => params["expectedSurface"] = expect,
                    Ok(None) => {}
                    Err(f) if f.err.code() == Some("runtime_unavailable") => return Socket::Unanswered(f.err.to_string()),
                    Err(f) => return Socket::Answered(Err(f.err)),
                }
            }
            if params.get("agentPrompt").is_some() && caps.iter().any(|c| c == PROMPT_DELIVERY) {
                envelope = request_uuid().map(|id| serde_json::json!({"orchestrationRequestId": id}));
            }
            // A receipt needs the request id prompt delivery carries; a host without it gives none, so none is asked.
            if envelope.is_none() {
                if let Some(obj) = params.as_object_mut() {
                    obj.remove("waitSubmitMs");
                }
            }
        }
        let screen = params.get("screen").is_some();
        match meta.exchange(method, Some(params), envelope, timeout_s) {
            Ok(reply) if screen && reply.get("terminal").and_then(|t| t.get("source")).is_none_or(|s| s.is_null()) => Socket::StreamOnly,
            Ok(reply) => Socket::Answered(proven(method, reply)),
            Err(f) if f.err.code() == Some("runtime_unavailable") && (idempotent || !f.sent) => Socket::Unanswered(f.err.to_string()),
            Err(f) => Socket::Answered(Err(f.err)),
        }
    }

    fn proven(method: &str, reply: serde_json::Value) -> Result<serde_json::Value, HostError> {
        let clip = |v: &serde_json::Value| v.to_string().chars().take(600).collect::<String>();
        match method {
            "terminal.send" if reply.get("send").and_then(|s| s.get("accepted")) != Some(&serde_json::Value::Bool(true)) => {
                Err(HostError::coded(format!("terminal.send: Orca did not accept the input ({})", clip(&reply)), "input_not_accepted"))
            }
            "terminal.close" => {
                let close = reply.get("close").cloned().unwrap_or_default();
                let killed = close.get("ptyKilled") == Some(&serde_json::Value::Bool(true));
                match close.get("ptyStopVerdict").filter(|v| !v.is_null()) {
                    Some(verdict) if !killed => {
                        let code = if verdict == "live" { "terminal_stop_live" } else { "terminal_stop_unverifiable" };
                        Err(HostError::coded(format!("terminal.close: PTY stop verdict {verdict} ({})", clip(&reply)), code))
                    }
                    _ => Ok(reply),
                }
            }
            _ => Ok(reply),
        }
    }

    impl PaneHost for Orca {
        fn name(&self) -> &str {
            "orca"
        }

        fn rate_limits(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
            if refresh {
                self.ask_resting_claude(timeout);
            }
            Some(self.account_list(timeout, refresh).map(super::ratelimits::with_logins))
        }

        fn status_plugin(&self, user_home: &std::path::Path) -> Option<&'static str> {
            // The plugin's hooks call this script, which Orca writes and keeps.
            use std::os::unix::fs::PermissionsExt as _;
            let script = std::fs::metadata(user_home.join(".orca/agent-hooks/claude-hook.sh"));
            script.is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).then_some(STATUS_PLUGIN)
        }

        fn kept_copies(&self, user_home: &std::path::Path) -> Vec<std::path::PathBuf> {
            let spelled = self.user_data.trim();
            if spelled.is_empty() {
                return Vec::new();
            }
            let root = match spelled.strip_prefix('~') {
                Some(rest) => std::path::PathBuf::from(format!("{}{rest}", user_home.display())),
                None => std::path::PathBuf::from(spelled),
            };
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            let mut out = Vec::new();
            for (store, sub) in ACCOUNT_LAYOUTS {
                let Ok(rd) = std::fs::read_dir(root.join(store)) else { continue };
                let mut names: Vec<std::ffi::OsString> = rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
                names.sort();
                out.extend(names.into_iter().map(|n| root.join(store).join(n).join(sub)));
            }
            out
        }

        fn present(&self) -> bool {
            program(&self.exe).is_ok_and(|exe| which(&exe).is_some())
        }

        fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            let reply = self.call(&["terminal", "list", "--include-visual-layouts"], timeout)?;
            self.panes_in(&reply)
        }

        fn start(&self, start: &Start) -> Result<String, HostError> {
            let (made, in_place) = match self.start_in_place(start) {
                samepane::InPlace::Started(made) => (made, true),
                samepane::InPlace::NewTab => (self.create(start)?, false),
                samepane::InPlace::Failed(err) => return Err(err),
            };
            let handle = need_str(&made, "terminal create", &["terminal.handle"])?;
            // A pane no window draws keeps the grid Orca gave it, so a too-narrow one is resized here ([`fit`]).
            let fitted = self.fit(&handle);
            let _ = self.title(&handle, &start.title);
            let (state, listed) = self.mount(&handle);
            if let Ok(mut map) = self.mounts.lock() { map.insert(handle.clone(), state); }
            let pane_key = listed.or_else(|| samepane::made_key(&made));
            // Back in its old tab only when Orca names that very pane.
            let said = start.had.as_ref().filter(|had| in_place && pane_key.as_deref() == Some(had.key.as_str()))
                .map(|had| format!("it came back in its old tab{}", self.close_left_behind(&had.titles, &had.key, false)));
            let moved = if in_place { None } else { pane_key.as_deref().and_then(|used| self.close_moved_from(start, used)) };
            let said: Vec<String> = [said, self.not_in_its_group(start), moved, fitted].into_iter().flatten().collect();
            let said = (!said.is_empty()).then(|| said.join("; "));
            if let Ok(mut map) = self.landings.lock() { map.insert(handle.clone(), Landed { pane_key, said }); }
            Ok(handle)
        }

        fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            tail_now(&self.screen(handle, 0.0)?, lines)
        }

        fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            tail_now(&self.screen(handle, self.pane_tail_ttl_s)?, lines)
        }

        /// One `terminal read --screen`. Orca may answer it from the output stream when it has no rendered screen: that names no
        /// draft whatever the box holds, so it is no look.
        fn look(&self, handle: &str, lines: usize) -> Result<(String, Draft), HostError> {
            let shown = self.screen(handle, 0.0)?;
            if shown.get("terminal").and_then(|t| t.get("source")).and_then(|v| v.as_str()) != Some("screen") {
                return Err(HostError::unreadable("its rendered screen did not read"));
            }
            Ok((screen_tail(&shown, lines), Ok(draft_from_read(&shown, &self.suggestion_hints))))
        }

        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            self.send_reply(handle, text, enter, None).map(|_| ())
        }

        /// Orca pastes a line itself, but only one with its Enter; without it the words arrive as keys. Fleet lifts words, and so puts
        /// them back, only from a box that takes a paste ([`one_row_box`]).
        fn put_back(&self, handle: &str, words: &str) -> Result<(), HostError> {
            let paste = words != super::SHELL_SIGN && words.contains('!');
            self.send(handle, &if paste { super::bracketed(words) } else { words.to_owned() }, false)
        }

        fn send_submit(&self, handle: &str, text: &str) -> Result<Option<bool>, HostError> {
            if self.wait_submit_s == 0 || text.trim().is_empty() {
                return self.send(handle, text, true).map(|()| None);
            }
            let wait = self.wait_submit_s.to_string();
            let reply = match self.send_reply(handle, text, true, Some(&wait)) {
                Ok(reply) => reply,
                // An older host refuses --wait-submit before any input ("No input was sent"): the line goes plain, unproven.
                Err(err) if err.to_string().contains("--wait-submit") && err.code() != Some("terminal_handle_stale") => {
                    return self.send(handle, text, true).map(|()| None);
                }
                Err(err) => return Err(err),
            };
            // Orca's prompt receipt (cli terminal-format `prompt.stages`): `turn_started` is the line seen to start a turn.
            Ok(reply.get("send").and_then(|s| s.get("prompt")).filter(|p| p.is_object()).map(|p| {
                p.get("stages").and_then(|s| s.as_array()).is_some_and(|s| s.iter().any(|x| x == "turn_started"))
            }))
        }

        fn stop(&self, handle: &str) -> Result<(), HostError> {
            self.call(&["terminal", "close", "--terminal", handle], None).map(|_| ())
        }

        fn stop_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, HostError> {
            self.stopped_in_place(handle, within_s).or_else(|why| self.stop(handle).map(|()| Stopped::Closed(why)))
        }

        fn close_dead_tabs(&self, titles: &[String], used: &str, ended: bool) -> String {
            self.close_left_behind(titles, used, ended)
        }

        fn tab_groups(&self, pane_key: &str) -> Result<Option<TabGroups>, HostError> {
            self.groups_around(pane_key)
        }

        fn move_tab(&self, pane_key: &str, from: &TabGroups, to: &GroupMove) -> Result<TabGroups, HostError> {
            self.moved_to_group(pane_key, from, to)
        }

        fn tail_readable(&self, handle: &str, lines: usize) -> Result<Readable, HostError> {
            self.readable(handle, lines)
        }

        fn tail_readable_within(&self, handle: &str, lines: usize, wait: std::time::Duration) -> Result<Readable, HostError> {
            self.readable_within(handle, lines, wait)
        }

        fn fit_pane(&self, handle: &str) -> String {
            self.refit(handle).unwrap_or_default()
        }

        fn draft(&self, handle: &str) -> Option<Draft> {
            Some(self.read_draft(handle))
        }

        fn parked(&self, handle: &str) -> Option<bool> {
            self.strict_parked(handle)
        }

        fn reads_composer(&self) -> bool {
            true
        }

        fn conditional_send(&self) -> bool {
            true
        }

        fn send_fold_input(
            &self,
            pane: &str,
            leader: i64,
            expected: &str,
            text: &str,
            enter: bool,
        ) -> Result<bool, HostError> {
            if !enter || pane.is_empty() || leader <= 0 {
                return Ok(false);
            }
            let rows = self.list(None)?;
            let found: Vec<&Pane> = rows.iter().filter(|row| row.handle == pane && (row.alive || row.orphaned)).collect();
            if found.len() != 1 || found[0].leader.is_some_and(|known| known != leader) {
                return Ok(false);
            }
            match self.read_draft(pane)? {
                (held, DraftState::String) if held == expected => {}
                _ => return Ok(false),
            }
            self.send(pane, text, enter)?;
            Ok(true)
        }

        fn queued_send_hint(&self, handle: &str) -> Option<String> {
            Some(format!(
                "orca orchestration send --to {handle} --type question --subject \"<one-line check-in>\" --json"
            ))
        }

        fn place(
            &self,
            start: &Start,
            prior: Option<&str>,
            recorded: Option<&str>,
        ) -> Result<Option<String>, HostError> {
            place(self, start, prior, recorded)
        }

        fn reattach(&self, handle: &str) -> Result<(), HostError> {
            self.call(&["terminal", "switch", "--terminal", handle], None).map(|_| ())
        }

        fn title(&self, handle: &str, label: &str) -> Result<(), HostError> {
            if label.is_empty() {
                return Err(HostError::refused("orca terminal title: empty title"));
            }
            let _ = self.call(&["terminal", "set-pane-title", "--terminal", handle, "--title", label], None);
            self.call(&["terminal", "rename", "--terminal", handle, "--title", label], None)
                .map(|_| ())
        }

        fn mount_of(&self, handle: &str) -> Option<String> {
            self.mounts.lock().ok().and_then(|m| m.get(handle).cloned())
        }

        fn landed(&self, handle: &str) -> Landed {
            self.landings.lock().ok().and_then(|m| m.get(handle).cloned()).unwrap_or_default()
        }

        fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> {
            let before = self.list(None)?;
            let prior = before.iter().find(|row| row.handle == handle && row.live()).cloned();
            let mut start = start.clone();
            if let Some(prior) = prior {
                start.had = start.had.or_else(|| prior.pane_key.clone().map(|key| HadPane { key, ..HadPane::default() }));
                let wait_s = start_wait_cap(self.host_timeout_s);
                let deadline = crate::record::now_epoch() + wait_s.max(0.0);
                self.stop_in_place(&prior.handle, wait_s)?;
                loop {
                    let fresh = self.list(None)?;
                    let still = fresh.iter().any(|row| row.handle == prior.handle && row.live());
                    if !still {
                        break;
                    }
                    if crate::record::now_epoch() >= deadline {
                        return Err(HostError::refused(format!(
                            "orca terminal replace: old pane {} still present after close; refusing to open a second pane",
                            prior.handle
                        )));
                    }
                    sleep_short(0.05);
                }
            }
            self.start(&start)
        }

        fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
            let reply = self.call(&["terminal", "list"], None)?;
            let terminals = reply
                .get("terminals")
                .and_then(|v| v.as_array())
                .ok_or_else(|| HostError::unreadable("terminal list has no complete terminal array"))?;
            inventory(terminals)
        }

        fn workspace_note(&self, folder: &str) -> Option<Result<Option<String>, HostError>> {
            Some(self.note_at(folder))
        }

        fn set_workspace_note(&self, folder: &str, note: &str) -> Result<(), HostError> {
            self.write_note(folder, note)
        }

        fn waiting(&self) -> Option<Result<BTreeMap<String, Waiting>, HostError>> {
            Some(self.waiting_panes())
        }

        fn projects(&self) -> Option<Result<Vec<Project>, HostError>> {
            // Orca's runtime `repo.list` (the CLI's `orca repo list`): every project, hidden ones included. Over the
            // runtime socket only: a gc pass or a doctor read never boots an Orca CLI (an Electron) to ask.
            Some(self.socket_only("repo.list", serde_json::json!({})).and_then(|reply| projects_from(&reply)))
        }

        fn remove_project(&self, id: &str) -> Result<(), HostError> {
            // Orca's runtime `repo.rm` → `runtime.removeProject` → its repositories' `remove`: the same function the
            // sidebar's Remove button reaches (`repos:removeForHost` calls `runtime.removeProject` for a local project),
            // which stops the project's terminals, drops the entry, and leaves the folder alone. Orca's CLI has no verb
            // for it (1.4.308), so with no runtime socket here nothing is removed.
            let id = id.trim();
            if id.is_empty() || id.contains(char::is_whitespace) {
                return Err(HostError::refused("orca repo.rm: a project id is one non-empty word"));
            }
            let reply = self.socket_only("repo.rm", serde_json::json!({"repo": format!("id:{id}")}))?;
            if reply.get("removed") == Some(&serde_json::Value::Bool(true)) {
                Ok(())
            } else {
                let said: String = reply.to_string().chars().take(300).collect();
                Err(HostError::unreadable(format!("orca repo.rm {id}: Orca did not answer removed ({said})")))
            }
        }
    }

    /// The projects in a runtime `repo.list` reply (`{"repos": [{id, path, displayName, executionHostId?}, ...]}`). A reply
    /// with no `repos` array, or a row with no id or no path, is unreadable: the whole list is UNKNOWN, never a shorter one.
    pub fn projects_from(reply: &serde_json::Value) -> Result<Vec<Project>, HostError> {
        let rows = reply
            .get("repos")
            .and_then(|v| v.as_array())
            .ok_or_else(|| HostError::unreadable("orca repo.list has no complete repos array"))?;
        let text = |row: &serde_json::Value, key: &str| row.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        rows.iter()
            .map(|row| {
                let (Some(id), Some(path)) = (text(row, "id"), text(row, "path")) else {
                    return Err(HostError::unreadable("orca repo.list names a project with no id or no path"));
                };
                let remote = text(row, "executionHostId").filter(|h| h != "local");
                Ok(Project { name: text(row, "displayName").unwrap_or_else(|| id.clone()), id, path, remote })
            })
            .collect()
    }

    impl Orca {
        /// One request over this machine's own running Orca's runtime socket, never its CLI: `runtime_unavailable` when no
        /// runtime answers here (no metadata, a remote env, an injected runner).
        fn socket_only(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, HostError> {
            let Some(runtime) = self.runtime() else {
                return Err(HostError::coded(format!("orca {method}: no running Orca's runtime socket answers here"), "runtime_unavailable"));
            };
            runtime_call(&runtime, method, Some(params), self.host_timeout_s.max(0.1))
        }
    }

    impl Orca {
        /// Answers the tab's state and the pane's lasting key, from the one list it reads.
        fn mount(&self, handle: &str) -> (String, Option<String>) {
            let mut found = self.tab_state(handle);
            if found.0 == "orphan" {
                let _ = self.reattach(handle);
                found = self.tab_state(handle);
            }
            found
        }

        fn tab_state(&self, handle: &str) -> (String, Option<String>) {
            match self.list(None).ok().and_then(|rows| rows.into_iter().find(|row| row.handle == handle)) {
                None => ("unknown".to_owned(), None),
                Some(row) if row.orphaned => ("orphan".to_owned(), row.pane_key),
                Some(row) => ("tab".to_owned(), row.pane_key),
            }
        }

        fn not_in_its_group(&self, start: &Start) -> Option<String> {
            let (folder, place) = (start.folder.as_deref()?.trim(), start.place.as_deref()?);
            let asked = !folder.is_empty() && self.order().first().is_some_and(|rung| rung == "home");
            (asked && normalize(&expand_home(folder)) != normalize(place)).then(|| format!("Orca did not take its project's folder {folder}, so its pane is under {place}"))
        }

        fn create(&self, start: &Start) -> Result<serde_json::Value, HostError> {
            // Filed under `start.place` (else `cwd`), it enters the seat's own folder first when that differs.
            let where_ = start.place.as_deref().filter(|p| !p.is_empty()).unwrap_or(&start.cwd);
            let line = if normalize(where_) == normalize(&start.cwd) { start.line.clone() } else { samepane::entered(&start.cwd, &start.line) };
            self.call(
                &[
                    "terminal", "create", "--worktree", &format!("path:{where_}"), "--title", &start.title,
                    "--command", &line,
                ],
                None,
            )
        }

        /// The panes of a `terminal list` reply.
        fn panes_in(&self, reply: &serde_json::Value) -> Result<Vec<Pane>, HostError> {
            let terminals = reply.get("terminals").and_then(|v| v.as_array()).ok_or_else(|| {
                HostError::unreadable("orca terminal list did not return a terminal array")
            })?;
            let tabs = tab_titles(reply);
            let named = terminals.iter().any(|row| row.get("ptyId").and_then(|v| v.as_str()).is_some_and(|p| !p.is_empty()));
            let led = match self.daemon_log().filter(|_| named) {
                Some(log) => leaders::pty_leaders(&log, self.daemon_log_read_bytes, self.leaders_max),
                None => leaders::Leaders::new(),
            };
            let boot = if named && !led.is_empty() {
                leaders::boot_time_of(&self.proc_root)
            } else {
                None
            };
            let now = self.clock.now();
            let mut rows = Vec::with_capacity(terminals.len());
            for row in terminals {
                if !row.is_object() {
                    continue;
                }
                let handle = row.get("handle").and_then(|v| v.as_str()).unwrap_or_default();
                let orphaned = row.get("orphaned").and_then(|v| v.as_bool()).unwrap_or(false);
                let connected = row.get("connected").and_then(|v| v.as_bool()).unwrap_or(false);
                let parked = orphaned
                    && connected
                    && row
                        .get("recordedPaneKey")
                        .and_then(|v| v.as_str())
                        .is_some_and(|key| !key.is_empty());
                let title = row.get("title").and_then(|v| v.as_str()).map(str::to_owned);
                let tab_id = row.get("tabId").and_then(|v| v.as_str());
                let tab_title = tab_id.and_then(|id| tabs.get(id).cloned());
                let agent = row.get("agentIdentity").and_then(|v| v.as_str()).map(str::to_owned);
                let shell = agent.is_none() && title.as_deref().is_some_and(is_shell_prompt);
                let pty = row.get("ptyId").and_then(|v| v.as_str()).map(str::to_owned);
                // The pane's identity across a reattach: its pty, and the live pid leading that pty's session.
                let leader = pty
                    .as_deref()
                    .and_then(|p| leaders::leader_of(p, &led, self.pty_start_slack_s, &self.proc_root, boot));
                let last_output_at = row.get("lastOutputAt").and_then(|v| v.as_f64()).map(|ms| ms / 1000.0);
                rows.push(Pane {
                    handle: handle.to_owned(),
                    title,
                    tab_title,
                    cwd: row.get("worktreePath").and_then(|v| v.as_str()).map(str::to_owned),
                    alive: connected && !samepane::dead(row) && (!orphaned || parked),
                    orphaned: orphaned && connected && !parked,
                    parked,
                    pty,
                    leader,
                    shell,
                    agent,
                    command: None,
                    pane_key: samepane::pane_key(row),
                    last_output_s: last_output_at.map(|at| (now - at).max(0.0)),
                    last_output_at,
                });
            }
            Ok(rows)
        }
    }

    /// The placement walk: the folder `start` is filed under, from `seats.orca_place_order`.
    pub fn place(
        host: &Orca,
        start: &Start,
        prior: Option<&str>,
        recorded: Option<&str>,
    ) -> Result<Option<String>, HostError> {
        let cwd = normalize(&start.cwd);
        let mut tried: Vec<String> = Vec::new();
        for rung in host.order() {
            let path = match rung.as_str() {
                "folder" => return pane_folder(host, &mut tried).map(Some),
                "home" => {
                    let Some(folder) = start.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { continue };
                    let path = normalize(&expand_home(folder));
                    let small = host.pane_folder().trim();
                    let is_small = !small.is_empty() && path == normalize(&expand_home(small));
                    let group = is_project_group(small, folder);
                    if !is_checkout(&path) && !is_small && !group {
                        tried.push(format!("home {folder} (a folder workspace, no checkout: Orca would watch every folder under it)"));
                        continue;
                    }
                    // The `folder` rung makes and adds the small folder itself.
                    let known = known_place(host, &path, rung, &mut tried)? || (!is_small && add_place(host, &path, &mut tried)?);
                    if known { return Ok(Some(path)); }
                    continue;
                }
                "cwd" => Some(start.cwd.clone()).filter(|s| !s.is_empty()),
                "record" => recorded.and_then(|value| value.split_once("::").map(|(_, path)| path.to_owned())),
                "pane" => prior.map(str::to_owned),
                "project" => {
                    match host.call_in(&["worktree", "current"], None, Some(&start.cwd)) {
                        Ok(reply) => walk(&reply, "worktree.path", false, false).and_then(|p| p.as_str().map(str::to_owned)),
                        Err(err) if err.code() == Some("selector_not_found") => {
                            tried.push("project (selector_not_found)".to_owned());
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                other => return Err(HostError::coded(
                    format!("seats.orca_place_order names {other:?}, which is not home, cwd, record, pane, project or folder"),
                    "bad_rung",
                )),
            };
            let Some(path) = path.filter(|s| !s.is_empty()) else { continue };
            // Only the record may name a repo inside the seat's umbrella folder. All other
            // non-home candidates must contain the seat, and none may be a broad folder workspace.
            if !holds(&path, &cwd) && !(rung == "record" && inside(&path, &cwd)) {
                tried.push(format!("{rung} {path} (does not hold {cwd})"));
                continue;
            }
            if !is_checkout(&path) {
                tried.push(format!("{rung} {path} (a folder workspace, no checkout: Orca would watch every folder under it)"));
                continue;
            }
            if known_place(host, &path, rung, &mut tried)? { return Ok(Some(path)); }
        }
        Err(HostError::coded(
            format!(
                "orca terminal create: no worktree Orca knows holds {cwd}; tried {}",
                if tried.is_empty() {
                    "nothing".to_owned()
                } else {
                    tried.join("; ")
                }
            ),
            "selector_not_found",
        ))
    }

    /// A candidate is known only when the host proves its selector. An operational failure is
    /// not absence: propagate it instead of trying another place before a destructive relaunch.
    fn known_place(host: &Orca, path: &str, rung: &str, tried: &mut Vec<String>) -> Result<bool, HostError> {
        match host.call(&["worktree", "show", "--worktree", &format!("path:{path}")], None) {
            Ok(_) => Ok(true),
            Err(err) if err.code() == Some("selector_not_found") => {
                tried.push(format!("{rung} {path} (selector_not_found)"));
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    /// The folder that holds a small folder for each project without a checkout: `orca-projects` beside the pane folder
    /// `small` (`seats.orca_pane_folder`). None when that is unset.
    fn project_groups(small: &str) -> Option<std::path::PathBuf> {
        let small = small.trim();
        if small.is_empty() { return None; }
        Some(std::path::Path::new(&expand_home(small)).parent()?.join("orca-projects"))
    }

    /// The small folder of its own that project `name` gets when it has no checkout: Orca shows it under that name.
    pub fn project_group(small: &str, name: &str) -> Option<String> {
        if name.is_empty() { return None; }
        project_groups(small).map(|root| root.join(name).to_string_lossy().into_owned())
    }

    /// Whether `folder` is such a project's folder.
    fn is_project_group(small: &str, folder: &str) -> bool {
        let folder = expand_home(folder);
        let folder = std::path::Path::new(&folder);
        folder.file_name().is_some() && folder.parent().is_some() && folder.parent() == project_groups(small).as_deref()
    }

    /// Add a project's folder Orca does not list yet, made first when it is a project's own small one. Whether Orca knows
    /// it then is what a fresh `show` says, never the add's own answer (another start may have added it). One that is not
    /// taken costs the seat its group, never its start: the walk goes on, and the start's line says so ([`Orca::start`]).
    fn add_place(host: &Orca, path: &str, tried: &mut Vec<String>) -> Result<bool, HostError> {
        let kind = if is_checkout(path) { "git" } else { "folder" };
        let added = match std::fs::create_dir_all(path) {
            Ok(()) => host.call(&["repo", "add", "--path", path, "--kind", kind], None).map(|_| ()),
            Err(err) => Err(HostError::unreadable(format!("{path}: {err}"))),
        };
        if known_place(host, path, "home, added,", tried)? { return Ok(true); }
        let why = added.err().map_or_else(|| "Orca took the add and does not list it".to_owned(), |e| e.to_string());
        eprintln!("orca repo add {path}: {why}; the pane is filed by the next rung of seats.orca_place_order");
        Ok(false)
    }

    fn pane_folder(host: &Orca, tried: &mut Vec<String>) -> Result<String, HostError> {
        let spelled = host.pane_folder().trim();
        if spelled.is_empty() {
            tried.push("folder (seats.orca_pane_folder is empty)".to_owned());
            return Err(HostError::coded(
                format!("orca terminal create: no place for the pane; tried {}", tried.join("; ")),
                "selector_not_found",
            ));
        }
        let path = expand_home(spelled);
        std::fs::create_dir_all(&path).map_err(|err| HostError::unreadable(format!("orca pane folder {path}: {err}")))?;
        let path = normalize(&path);
        if !known_place(host, &path, "folder", tried)? {
            host.call(&["repo", "add", "--path", &path, "--kind", "folder"], None)?;
            // Unlike a candidate miss, the post-add proof must not fall through to another rung.
            host.call(&["worktree", "show", "--worktree", &format!("path:{path}")], None)?;
        }
        Ok(path)
    }

    /// Orca answers `worktreePath` "" for a terminal whose worktree it no longer registers, while its
    /// `worktreeId` (`<repo id>::<path>`) and `ptyId` (the same with an `@@<incarnation>` suffix) still
    /// name the folder. The ids are tried in that order; a relative or empty path names nothing.
    pub fn named_folder(row: &serde_json::Value) -> Option<String> {
        for (key, suffixed) in [("worktreeId", false), ("ptyId", true)] {
            let Some(value) = row.get(key).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some((_, raw)) = value.split_once("::") else {
                continue;
            };
            let path = if suffixed {
                raw.rsplit_once("@@").map(|(head, _)| head).unwrap_or(raw)
            } else {
                raw
            };
            if !path.is_empty() && path.starts_with('/') {
                return Some(path.to_owned());
            }
        }
        None
    }

    pub fn placed(row: &serde_json::Value, handle: &str) -> Result<Option<String>, HostError> {
        if row.get("worktreePath").is_none() {
            return Err(HostError::unreadable(
                "terminal list omits a worktree binding",
            ));
        }
        match row.get("worktreePath") {
            Some(serde_json::Value::String(path)) if !path.is_empty() => {
                return Ok(Some(path.clone()))
            }
            Some(serde_json::Value::Null) | Some(serde_json::Value::String(_)) => {}
            Some(_) => {
                return Err(HostError::unreadable(format!(
                    "terminal list has an invalid worktree binding for {handle}"
                )))
            }
            None => unreachable!("the key was checked above"),
        }
        if let Some(named) = named_folder(row) {
            return Ok(Some(named));
        }
        let connected = row.get("connected").and_then(|v| v.as_bool());
        let orphaned = row.get("orphaned").and_then(|v| v.as_bool()) == Some(true);
        let parked = connected == Some(true)
            && row
                .get("recordedPaneKey")
                .and_then(|v| v.as_str())
                .is_some_and(|key| !key.is_empty());
        if !orphaned || connected.is_none() || parked {
            return Err(HostError::coded(
                format!(
                    "orca terminal list: live pane {handle} names no worktree path; which room holds it is unknown"
                ),
                "no worktreePath on a pane that may be live",
            ));
        }
        say_unplaced(handle);
        Ok(None)
    }

    pub fn inventory(terminals: &[serde_json::Value]) -> Result<Vec<(String, Option<String>)>, HostError> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        for row in terminals {
            if !row.is_object() {
                return Err(HostError::unreadable(
                    "terminal list has a row that is not an object",
                ));
            }
            let handle = row.get("handle").and_then(|v| v.as_str()).unwrap_or_default();
            if handle.is_empty() || !seen.insert(handle.to_owned()) {
                return Err(HostError::unreadable(
                    "terminal list has an invalid or duplicate handle",
                ));
            }
            let cwd = placed(row, handle)?;
            if let Some(path) = &cwd {
                if !path.starts_with('/') {
                    return Err(HostError::unreadable(
                        "terminal list has an invalid worktree binding",
                    ));
                }
            }
            rows.push((handle.to_owned(), cwd));
        }
        Ok(rows)
    }

    fn say_unplaced(handle: &str) {
        use std::sync::{Mutex, OnceLock};
        static SAID: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
        let said = SAID.get_or_init(|| Mutex::new(BTreeSet::new()));
        let Ok(mut said) = said.lock() else { return };
        if said.insert(handle.to_owned()) {
            eprintln!(
                "orca terminal list: orphaned terminal {handle} names no folder; unplaced, it binds no room"
            );
        }
    }

    fn holds(path: &str, cwd: &str) -> bool {
        let real = normalize(path);
        let cwd = normalize(cwd);
        real == cwd || cwd.starts_with(&(real.trim_end_matches('/').to_owned() + "/"))
    }

    /// If `path` is INSIDE `cwd` or the same (the record's own worktree inside an umbrella folder).
    fn inside(path: &str, cwd: &str) -> bool {
        let real = normalize(path);
        let cwd = normalize(cwd);
        real == cwd || real.starts_with(&(cwd.trim_end_matches('/').to_owned() + "/"))
    }

    /// Does `path` name a checkout (it has `.git`)?
    fn is_checkout(path: &str) -> bool {
        std::path::Path::new(&expand_home(path)).join(".git").exists()
    }

    /// Expand a leading `~` against `$HOME` (a setting may spell the pane folder with `~`).
    pub fn expand_home(path: &str) -> String {
        let home = std::env::var("HOME").unwrap_or_default();
        fleetd_infra::fs::configwrite::tilde_path(path, Some(std::path::Path::new(&home)), fleetd_infra::fs::configwrite::TILDE_SLASH_NO_BARE).to_string_lossy().into_owned()
    }

    fn normalize(path: &str) -> String {
        if let Ok(real) = std::fs::canonicalize(path) { return real.to_string_lossy().into_owned(); }
        let abs = if path.starts_with('/') {
            path.to_owned()
        } else {
            let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            format!("{cwd}/{path}")
        };
        let mut parts: Vec<&str> = Vec::new();
        for part in abs.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        format!("/{}", parts.join("/"))
    }

    pub fn slots() -> Slots {
        let mut slots = Slots::default();
        slots.programs.push("orca");
        slots.sends.insert("orca", vec![vec!["terminal", "send"]]);
        slots.targets.insert("orca", vec!["--terminal"]);
        slots.texts.insert("orca", vec!["--text"]);
        slots.submits.insert("orca", vec!["--enter"]);
        slots
    }


    fn need_str(reply: &serde_json::Value, verb: &str, paths: &[&str]) -> Result<String, HostError> {
        for path in paths {
            if let Some(value) = walk(reply, path, false, false) {
                if let Some(s) = value.as_str() {
                    return Ok(s.to_owned());
                }
            }
        }
        Err(HostError::coded(
            format!(
                "orca {verb}: reply has no {}: {}",
                paths.join(" or "),
                serde_json::to_string(reply).unwrap_or_default().chars().take(300).collect::<String>()
            ),
            format!("missing {} in reply", paths.join(" or ")),
        ))
    }

    /// The dotted value at `path`, or `None`.
    fn walk(
        reply: &serde_json::Value,
        path: &str,
        nullable: bool,
        allow_empty: bool,
    ) -> Option<serde_json::Value> {
        let mut value = reply;
        for key in path.split('.') {
            value = value.as_object()?.get(key)?;
        }
        if value.is_null() && !nullable {
            return None;
        }
        if value.as_str() == Some("") && !allow_empty {
            return None;
        }
        Some(value.clone())
    }

    fn tab_titles(reply: &serde_json::Value) -> BTreeMap<String, String> {
        fn walk_node(
            node: &serde_json::Value,
            out: &mut BTreeMap<String, String>,
        ) {
            let Some(obj) = node.as_object() else { return };
            if let Some(tabs) = obj.get("tabs").and_then(|v| v.as_array()) {
                for tab in tabs {
                    let Some(tab) = tab.as_object() else { continue };
                    let tab_id = tab.get("tabId").and_then(|v| v.as_str());
                    let label = tab
                        .get("customTitle")
                        .and_then(|v| v.as_str())
                        .or_else(|| tab.get("title").and_then(|v| v.as_str()));
                    if let (Some(id), Some(label)) = (tab_id, label) {
                        if !label.is_empty() {
                            out.insert(id.to_owned(), label.to_owned());
                        }
                    }
                }
            }
            for side in ["root", "first", "second"] {
                if let Some(child) = obj.get(side) {
                    walk_node(child, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        if let Some(layouts) = reply.get("visualLayouts").and_then(|v| v.as_array()) {
            for layout in layouts {
                walk_node(layout, &mut out);
            }
        }
        out
    }

    fn draft_from_read(shown: &serde_json::Value, hints: &[(String, String)]) -> (String, DraftState) {
        let terminal = shown.get("terminal");
        let source_is_screen = terminal
            .and_then(|t| t.get("source"))
            .and_then(|v| v.as_str())
            == Some("screen");
        let field = terminal.and_then(|t| t.get("draft"));
        let value = match field {
            None => {
                if source_is_screen {
                    let tail = terminal
                        .and_then(|t| t.get("tail"))
                        .and_then(|v| v.as_array())
                        .map(|lines| {
                            lines
                                .iter()
                                .map(|l| l.as_str().map(str::to_owned).unwrap_or_else(|| l.to_string()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if let Some(framed) = screen_draft(&tail, hints) {
                        return (framed, DraftState::String);
                    }
                    if agy_ended(shown) || agy_boxless(shown) {
                        return (String::new(), DraftState::String);
                    }
                }
                None
            }
            Some(v) => Some(v),
        };
        let state = match value {
            // No draft named and no rendered screen: the answer came from the output stream, which names none whatever the box holds.
            None if !source_is_screen => DraftState::Unknown,
            None => DraftState::Missing,
            Some(serde_json::Value::Null) => DraftState::Null,
            Some(serde_json::Value::String(s)) => {
                if s.is_empty() && !source_is_screen {
                    // An empty string without a rendered screen cannot authorize a send (`:775-776`).
                    DraftState::Unknown
                } else {
                    return (s.clone(), DraftState::String);
                }
            }
            Some(_) => DraftState::NonString,
        };
        (String::new(), state)
    }

    /// The text in a known CLI's input box on a screen read as text ([`super::holds_line`]'s reader for every box but Claude
    /// Code's): [`screen_draft`] over its rows, with no suggestion hint, so a box's text is never set aside as a suggestion.
    pub fn screen_box(screen: &str) -> Option<String> {
        let rows: Vec<String> = screen.lines().map(str::to_owned).collect();
        screen_draft(&rows, &[])
    }

    fn screen_draft(lines: &[String], hints: &[(String, String)]) -> Option<String> {
        let rows: Vec<String> = lines.iter().map(|line| crate::health::strip_ansi(line).trim_end().to_owned()).collect();
        for box_spec in screen_composers() {
            match box_spec {
                ScreenBox::Framed { glyph, placeholders } => {
                    for i in (1..rows.len()).rev() {
                        if !rows[i].starts_with(glyph) || !rows[i - 1].trim_start().starts_with('\u{2500}')
                        {
                            continue;
                        }
                        let end = (i + 1..rows.len()).find(|&j| {
                            let s = rows[j].trim();
                            !s.is_empty() && s.chars().all(|c| c == '\u{2500}')
                        });
                        let Some(end) = end else { break };
                        let extra: Vec<&str> = rows[i + 1..end].iter().map(|r| r.trim()).collect();
                        let first = box_text(&rows[i][glyph.len()..], &placeholders, &[]);
                        return Some(join_first(first, &extra));
                    }
                }
                ScreenBox::Walled { cli, glyph, within, placeholders } => {
                    let hint = hints.iter().find(|(c, _)| c == cli).map(|(_, h)| h.as_str());
                    if let Some(found) = walled_draft(&rows, glyph, within, &placeholders, hint) {
                        return Some(found);
                    }
                }
                ScreenBox::Barred { glyph, within, placeholders } => {
                    if let Some(found) = barred_draft(&rows, glyph, within, &placeholders) {
                        return Some(found);
                    }
                }
                ScreenBox::Unframed { glyph, within, right, placeholders } => {
                    let hit = tail_rows(&rows, within)
                        .into_iter()
                        .rfind(|&i| {
                            rows[i].trim_start().starts_with(&format!("{glyph} "))
                                || rows[i].trim() == glyph
                        });
                    if let Some(start) = hit {
                        let rest = rows[start].trim_start();
                        let rest = rest.strip_prefix(glyph).unwrap_or(rest);
                        return Some(box_text(rest, &placeholders, &right));
                    }
                    continue;
                }
                ScreenBox::Ruled { within, footer } => {
                    if let Some(found) = ruled_draft(&rows, within, footer) {
                        return Some(found);
                    }
                }
                ScreenBox::Prompted { glyph, below, footers } => {
                    if let Some((_, found)) = prompted_draft(&rows, glyph, below, footers) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    enum ScreenBox {
        /// A box whose line sits between two rule lines (Devin).
        Framed { glyph: &'static str, placeholders: Vec<&'static str> },
        Barred { glyph: char, within: usize, placeholders: Vec<&'static str> },
        /// A box drawn with walls (`BOX`): a `╭..╮` top edge, `│` walls and a `╰..╯` bottom edge among the
        /// screen's last `within` non-blank rows (grok). "Walled" is the box's GEOMETRY; it is not the
        /// `state::LINE_REFUSING` seat state `duty.rs` prints as `{seat}: walled`.
        /// `cli` names the CLI's word in `seats.screen_suggestion_hints`.
        Walled { cli: &'static str, glyph: &'static str, within: usize, placeholders: Vec<&'static str> },
        /// A box drawn as two rule lines (`─`) with no glyph and no walls, the rows between them its typing (none when
        /// empty), its bottom rule the nearest one above a footer row `footer` names, both among the screen's last
        /// `within` non-blank rows (pi). The top rule may carry a label (pi's `── ⠋ Working ──`, `─── ↑ 3 more ──`).
        Ruled { within: usize, footer: fn(&str) -> bool },
        /// A box drawn as a bare prompt row (`glyph`) between two equal rule lines, then only rules and the CLI's own task
        /// rows (`below`, by their openings) down to one of its `footers` (agy: [`AGY_BOX`], [`prompted_draft`]).
        Prompted { glyph: &'static str, below: &'static [&'static str], footers: &'static [&'static str] },
        /// A box with no frame, whose line must sit among the screen's last rows (cursor-agent).
        Unframed {
            glyph: &'static str,
            within: usize,
            right: Vec<&'static str>,
            placeholders: Vec<&'static str>,
        },
    }

    fn screen_composers() -> Vec<ScreenBox> {
        vec![
            ScreenBox::Framed {
                glyph: "\u{276d}",
                placeholders: vec![
                    "Ask Devin to build features, fix bugs, or work on your code",
                    "Guide Devin while it works",
                    "Press Enter to send queued messages now",
                ],
            },
            ScreenBox::Unframed {
                glyph: "\u{2192}",
                within: 4,
                right: vec!["ctrl+c to stop"],
                placeholders: vec![
                    "Add a follow-up",
                    "Add a follow-up \u{2014} /plan to review and build",
                    "Plan, search, build anything",
                ],
            },
            ScreenBox::Barred {
                glyph: '\u{2503}',
                within: 3,
                placeholders: vec![
                    "Ask anything\u{2026} \"Fix a TODO in the codebase\"",
                    "Ask anything\u{2026} \"What is the tech stack of this project?\"",
                    "Ask anything\u{2026} \"Fix broken tests\"",
                ],
            },
            ScreenBox::Walled {
                cli: "grok",
                glyph: "\u{276f}",
                within: 3,
                placeholders: Vec::new(),
            },
            AGY_BOX,
            ScreenBox::Ruled { within: 12, footer: pi_stats_row },
            // Without this row nothing woke an idle Codex agent: every line to it was refused on "the pane's input box is
            // unknown (draft Missing)".
            ScreenBox::Unframed { glyph: "\u{203a}", within: 4, right: Vec::new(), placeholders: vec!["Ask Codex to do anything"] },
        ]
    }

    /// The rows between the two rule lines of a ruled box (`ScreenBox::Ruled`), joined by newlines: `""` for an empty
    /// box, else its typing; `None` when no row among the screen's last `within` non-blank rows is the box's footer,
    /// or no two rules stand above it in that window and above it (the screen frames no such box).
    fn ruled_draft(rows: &[String], within: usize, footer: fn(&str) -> bool) -> Option<String> {
        let window = tail_rows(rows, within);
        let foot = *window.iter().rev().find(|&&i| footer(&rows[i]))?;
        let bottom = *window.iter().rev().find(|&&i| i < foot && ruled(&rows[i]))?;
        let top = (0..bottom).rev().find(|&i| ruled(&rows[i]))?;
        Some(rows[top + 1..bottom].iter().map(|r| r.trim()).filter(|r| !r.is_empty()).collect::<Vec<_>>().join("\n"))
    }

    /// A rule line: `─` at both ends after trimming, whatever label it carries between them.
    fn ruled(row: &str) -> bool {
        edged(row, '\u{2500}', '\u{2500}')
    }

    /// pi's footer stats row: its context use `<pct>%/<window>`, or `?/<window>` before the first reply, the window
    /// in thousands or millions (pi `FooterComponent`: `${contextPercent}%/${formatTokens(contextWindow)}`, a context
    /// window never under 1000 tokens, so `216k`, `1.0M`).
    fn pi_stats_row(row: &str) -> bool {
        let cs: Vec<char> = row.chars().collect();
        (1..cs.len()).any(|i| {
            let pct = cs[i - 1] == '?' || (cs[i - 1] == '%' && i >= 2 && cs[i - 2].is_ascii_digit());
            let digits = cs[i + 1..].iter().take_while(|c| c.is_ascii_digit() || **c == '.').count();
            cs[i] == '/' && pct && digits > 0 && matches!(cs.get(i + 1 + digits), Some('k' | 'M'))
        })
    }

    /// Shipped footer suggestion hints (`(cli, hint)` pairs) that distinguish a CLI's own
    /// suggested completion from a human draft.
    const SCREEN_SUGGESTION_HINTS: &[(&str, &str)] = &[("grok", "accept suggestion")];

    fn suggestion_hints() -> Vec<(String, String)> {
        SCREEN_SUGGESTION_HINTS
            .iter()
            .map(|(cli, hint)| ((*cli).to_owned(), (*hint).to_owned()))
            .collect()
    }

    fn tail_rows(rows: &[String], within: usize) -> Vec<usize> {
        let nonblank: Vec<usize> = (0..rows.len()).filter(|&i| !rows[i].trim().is_empty()).collect();
        nonblank[nonblank.len().saturating_sub(within)..].to_vec()
    }

    fn edged(row: &str, left: char, right: char) -> bool {
        let s = row.trim();
        s.chars().count() >= 2 && s.starts_with(left) && s.ends_with(right)
    }

    const BAR_EDGE: &str = "\u{2579}\u{2580}";

    /// The row and column of a barred box's bottom edge, among the screen's last `within` non-blank rows.
    fn bar_edge(rows: &[String], within: usize) -> Option<(usize, usize)> {
        let bottom = *tail_rows(rows, within).iter().rev().find(|&&i| rows[i].trim_start().starts_with(BAR_EDGE))?;
        Some((bottom, rows[bottom].chars().count() - rows[bottom].trim_start().chars().count()))
    }

    /// Whether the screen shows OpenCode's box over a model row that is blank, or says it has no provider or that its
    /// model is unavailable.
    pub fn waits_for_model(screen: &str) -> bool {
        let rows: Vec<String> = screen.lines().map(|line| crate::health::strip_ansi(line).trim_end().to_owned()).collect();
        model_cell(&rows).is_some_and(|model| model.is_empty() || ["No provider selected", "(unavailable)"].iter().any(|word| model.contains(word)))
    }

    /// The last row in OpenCode's box: its agent and model, or `Shell` while the box takes a command for the shell.
    fn model_cell(rows: &[String]) -> Option<String> {
        screen_composers().iter().find_map(|spec| {
            let ScreenBox::Barred { glyph, within, .. } = spec else { return None };
            let (bottom, col) = bar_edge(rows, *within)?;
            // The box's own columns: a sidebar may stand on its right.
            let wide = rows[bottom].chars().skip(col + 1).take_while(|c| *c == '\u{2580}').count();
            let row = &rows[bottom.checked_sub(1)?];
            (row.chars().nth(col) == Some(*glyph)).then(|| row.chars().skip(col + 1).take(wide).collect::<String>().trim().to_owned())
        })
    }

    /// Whether OpenCode's box stands on `screen`, whatever its process is called.
    pub(crate) fn opencode_box(screen: &str) -> bool {
        model_cell(&screen.lines().map(|line| crate::health::strip_ansi(line).trim_end().to_owned()).collect::<Vec<_>>()).is_some()
    }

    /// What stands in the box of a program whose keys were looked at (OpenCode, pi), when it is one row: `""` for an empty box. None
    /// for every other box and for one of more rows.
    pub(crate) fn one_row_box(screen: &str) -> Option<String> {
        let rows: Vec<String> = screen.lines().map(|line| crate::health::strip_ansi(line).trim_end().to_owned()).collect();
        let held = screen_draft(&rows, &[]).filter(|held| !held.contains('\n'))?;
        screen_composers().into_iter().any(|spec| match spec {
            ScreenBox::Barred { glyph, within, placeholders } => barred_draft(&rows, glyph, within, &placeholders).as_ref() == Some(&held) && model_cell(&rows).is_some(),
            ScreenBox::Ruled { within, footer } => ruled_draft(&rows, within, footer).as_ref() == Some(&held),
            _ => false,
        }).then_some(held)
    }

    /// [`barred_text`], behind the sign of a command for the shell while the box takes one. Such a box is never empty:
    /// whoever pressed the key left it there, and a line sent then runs as a command.
    fn barred_draft(rows: &[String], glyph: char, within: usize, placeholders: &[&str]) -> Option<String> {
        let held = barred_text(rows, glyph, within, placeholders)?;
        if model_cell(rows).as_deref() != Some("Shell") { return Some(held); }
        Some(format!("{}{}", super::SHELL_SIGN, if held.starts_with("Run a command\u{2026} \"") { "" } else { held.as_str() }))
    }

    fn barred_text(rows: &[String], glyph: char, within: usize, placeholders: &[&str]) -> Option<String> {
        let (bottom, col) = bar_edge(rows, within)?;
        let barred = |row: &str| {
            let mut chars = row.chars();
            let lead: String = chars.by_ref().take(col).collect();
            lead.chars().count() == col && lead.trim().is_empty() && chars.next() == Some(glyph)
        };
        let mut top = bottom;
        while top > 0 && barred(&rows[top - 1]) {
            top -= 1;
        }
        let mut inner: Vec<String> = rows[top..bottom].iter().map(|r| r.chars().skip(col + 1).collect::<String>().trim().to_owned()).collect();
        // A message nobody answered stands right on the box where the host drops empty rows.
        inner.drain(..fleetd_bones::seat_passes::box_top(&inner, !rows.iter().any(|r| r.trim().is_empty())));
        if inner.len() < 3 || !inner[0].is_empty() {
            return None;
        }
        let mut typed: Vec<&str> = inner[1..inner.len() - 1].iter().map(String::as_str).collect();
        while typed.last().is_some_and(|t| t.is_empty()) {
            typed.pop();
        }
        let Some(head) = typed.first() else { return Some(String::new()) };
        let first = box_text(head, placeholders, &[]);
        Some(if typed.len() > 1 {
            let mut all = vec![first];
            all.extend(typed[1..].iter().map(|t| (*t).to_owned()));
            all.join("\n").trim().to_owned()
        } else {
            first
        })
    }

    fn walled_draft(rows: &[String], glyph: &str, within: usize, placeholders: &[&str], suggestion: Option<&str>) -> Option<String> {
        let bottom = tail_rows(rows, within).into_iter().rev().find(|&i| edged(&rows[i], '\u{2570}', '\u{256f}'))?;
        let mut top = bottom.checked_sub(1)?;
        while edged(&rows[top], '\u{2502}', '\u{2502}') {
            top = top.checked_sub(1)?;
        }
        if top + 1 == bottom || !edged(&rows[top], '\u{256d}', '\u{256e}') {
            return None;
        }
        let inner: Vec<String> = (top + 1..bottom).map(|i| unwalled(&rows[i])).collect();
        let first_row = &inner[0];
        if first_row != glyph && !first_row.starts_with(&format!("{glyph} ")) {
            return None;
        }
        if suggestion.is_some_and(|hint| rows[bottom + 1..].iter().any(|row| row.contains(hint))) {
            return Some(String::new());
        }
        let first = box_text(&first_row[glyph.len()..], placeholders, &[]);
        Some(join_first(first, &inner[1..].iter().map(String::as_str).collect::<Vec<_>>()))
    }

    fn unwalled(row: &str) -> String {
        let cs: Vec<char> = row.trim().chars().collect();
        cs.get(1..cs.len().saturating_sub(1)).map(|m| m.iter().collect::<String>().trim().to_owned()).unwrap_or_default()
    }

    fn join_first(first: String, extra: &[&str]) -> String {
        if extra.iter().all(|e| e.is_empty()) { return first; }
        std::iter::once(first.as_str()).chain(extra.iter().copied()).collect::<Vec<_>>().join("\n").trim().to_owned()
    }

    fn box_text(text: &str, placeholders: &[&str], right: &[&str]) -> String {
        let mut text = text.trim();
        // A hint drawn at the right end of the line, past a run of spaces.
        let (left, hint) = match text.split_once("   ") {
            Some((left, hint)) => (left, Some(hint)),
            None => (text, None),
        };
        if let Some(hint) = hint {
            if right.contains(&hint.trim()) {
                text = left.trim();
            }
        }
        let cut = text
            .strip_suffix('\u{2026}')
            .map(|t| t.trim_end().to_owned());
        let empty = text.is_empty()
            || placeholders.contains(&text)
            || cut.as_deref().is_some_and(|cut| {
                cut.chars().count() >= 8 && placeholders.iter().any(|p| p.starts_with(cut))
            });
        if empty {
            String::new()
        } else {
            text.to_owned()
        }
    }

    /// Whether a rendered screen whose box [`screen_draft`] did not find is agy's own with no box drawn: its last row
    /// is agy's status bar (the hint, a run of blanks, ` · ` words) and either the hint is `esc to cancel` with agy's
    /// own work standing over it and no box rule over the bar, or it is `? for shortcuts` with helpers named (the bar's
    /// own `subagent` word) and no box rule near the bar. No text of a person shows in it, so a line goes in: agy
    /// queues it. Claude Code's footer under its ruled box and a page's own `esc to cancel` are neither, and stay
    /// unproven.
    fn agy_boxless(shown: &serde_json::Value) -> bool {
        let Some(tail) = shown.get("terminal").and_then(|t| t.get("tail")).and_then(|v| v.as_array()) else { return false };
        let rows: Vec<String> = tail.iter().filter_map(|l| l.as_str()).map(|l| crate::health::strip_ansi(l).trim().to_owned()).filter(|l| !l.is_empty()).collect();
        let Some((bar, above)) = rows.split_last() else { return false };
        let words = |hint: &str| bar.strip_prefix(hint).filter(|rest| rest.starts_with("   ") && rest.contains(" \u{b7} "));
        let no_rule = || !above.iter().rev().take(6).any(|row| ruled(row));
        (words("esc to cancel").is_some() && no_rule() && above.iter().any(|row| agy_working(row)))
            || words("? for shortcuts").is_some_and(|rest| rest.contains("subagent") && no_rule())
    }

    /// Whether `row` is agy's own working line, by the reader `agy_signin` already ships for it
    /// (`crate::agy_signin::working_line`): a spinner glyph, a `running...` / `thinking...` / `working...` line,
    /// or a working footer. A rule, a box row or a page's prose is none.
    fn agy_working(row: &str) -> bool {
        crate::agy_signin::working_line(row)
    }

    fn agy_ended(shown: &serde_json::Value) -> bool {
        let terminal = shown.get("terminal");
        if terminal.and_then(|t| t.get("source")).and_then(|v| v.as_str()) != Some("screen") {
            return false;
        }
        match terminal.and_then(|t| t.get("draft")) {
            Some(serde_json::Value::String(s)) if s.is_empty() => {}
            Some(serde_json::Value::Null) | None => {}
            _ => return false,
        }
        let tail: Vec<String> = terminal
            .and_then(|t| t.get("tail"))
            .and_then(|v| v.as_array())
            .map(|lines| {
                lines
                    .iter()
                    .map(|l| l.as_str().map(str::to_owned).unwrap_or_else(|| l.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        agy_failure_screen(&tail)
    }

    fn agy_failure_screen(lines: &[String]) -> bool {
        let rows: Vec<String> = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim_end().to_owned())
            .collect();
        let Some(end) = agy_composer_end(&rows) else { return false };
        if end < 3 {
            return false;
        }
        let warning = &rows[end - 3];
        // A bare API 500, or the renderer's `STATUS (code NNN): ...` prefix, is the native warning.
        let api_500 = warning.trim_start_matches('\u{26a0}').trim_start_matches('\u{fe0f}').trim_start();
        if api_500.starts_with("API Error: 500") {
            return true;
        }
        warning.contains(" (code ") && warning.split(" (code ").nth(1).is_some_and(|rest| {
            rest.len() >= 4 && rest.as_bytes()[..3].iter().all(u8::is_ascii_digit) && rest.as_bytes()[3] == b')'
        })
    }

    fn agy_composer_end(rows: &[String]) -> Option<usize> {
        let ScreenBox::Prompted { glyph, below, footers } = AGY_BOX else { return None };
        prompted_draft(rows, glyph, below, footers).filter(|(_, text)| text.is_empty()).map(|(at, _)| at + 1)
    }

    /// agy's (Antigravity CLI) box, measured on its panes at rest and at work, where it draws the same box over its
    /// other footer and names its helpers under it.
    const AGY_BOX: ScreenBox = ScreenBox::Prompted { glyph: ">", below: &["\u{25cf} [", "\u{25cf} Agent(", "\u{2193} "], footers: &["? for shortcuts", "esc to cancel"] };

    /// The text in a prompted box ([`ScreenBox::Prompted`]) with the index of its prompt row among the screen's non-blank rows, else `None`.
    fn prompted_draft(rows: &[String], glyph: &str, below: &[&str], footers: &[&str]) -> Option<(usize, String)> {
        let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).filter(|r| !r.trim().is_empty()).collect();
        let only_rule = |s: &str| !s.is_empty() && s.chars().all(|c| c == '\u{2500}');
        let typed = format!("{glyph} ");
        let at = (1..rows.len()).rev().find(|&i| rows[i] == glyph || rows[i].starts_with(&typed))?;
        let rule = rows[at - 1];
        if rule.chars().count() < 3 || !only_rule(rule) {
            return None;
        }
        let close = (at + 1..rows.len()).find(|&j| rows[j].trim() == rule)?;
        let after: Vec<&str> = rows[close + 1..].iter().map(|r| r.trim()).collect();
        if let Some((last, middle)) = after.split_last() {
            if !middle.iter().all(|r| only_rule(r) || below.iter().any(|b| r.starts_with(b))) {
                return None;
            }
            if !(footers.iter().any(|f| last.starts_with(f)) || only_rule(last) || model_row(rows[rows.len() - 1], rule)) {
                return None;
            }
        }
        let first = box_text(&rows[at][glyph.len()..], &[], &[]);
        let extra: Vec<&str> = rows[at + 1..close].iter().map(|r| r.trim()).collect();
        Some((at, join_first(first, &extra)))
    }

    /// Whether `row` is the status row agy draws alone once the box holds text: right-aligned to the box's `rule`, past
    /// a run of blanks, ending in ` · ` words. By shape, never by a model's name; a shorter line of output is none.
    fn model_row(row: &str, rule: &str) -> bool {
        row.chars().count() + 2 >= rule.chars().count() && row.rsplit_once("   ").is_some_and(|(_, words)| words.contains(" \u{b7} "))
    }

    fn is_shell_prompt(title: &str) -> bool {
        // `^[^\s@]+@[^\s:]+:\s*\S`
        let Some((left, right)) = title.split_once(':') else { return false };
        let Some((user, host)) = left.split_once('@') else { return false };
        !user.is_empty()
            && !user.contains(char::is_whitespace)
            && !host.is_empty()
            && !host.contains(char::is_whitespace)
            && !host.contains(':')
            && right.trim_start().chars().next().is_some()
    }

    /// The wall-clock start used by `replace`'s retirement wait: `EXIT_WAIT_DEFAULT_S` is the caller's when
    /// it supplies one; this port has no such setting, so it reuses the host cap as the bound (never an
    /// unbounded wait).
    fn start_wait_cap(host_timeout_s: f64) -> f64 {
        host_timeout_s
    }

    #[cfg(test)]
    mod hardening_w2_tests {
        use super::*;
        use std::os::unix::net::UnixListener;

        #[test]
        fn runtime_exchange_handles_non_finite_and_huge_timeout_without_panic() {
            let dir = std::env::temp_dir().join(format!("g5-w2-orca-sock-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("orca.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let srv = std::thread::spawn(move || {
                for _ in 0..2 {
                    if let Ok((stream, _)) = listener.accept() {
                        drop(stream);
                    }
                }
            });
            let meta = RuntimeMeta {
                endpoint: sock.to_string_lossy().into_owned(),
                token: "tok".into(),
                runtime_id: None,
            };
            let r1 = meta.exchange("ping", None, None, f64::INFINITY);
            let r2 = meta.exchange("ping", None, None, 1e30);
            let _ = srv.join();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(r1.is_err());
            assert!(r2.is_err());
        }

        fn read_request_id(stream: &std::os::unix::net::UnixStream) -> String {
            use std::io::{BufRead, BufReader};
            let mut reader = BufReader::new(stream.try_clone().expect("clone unix stream"));
            let mut req_line = String::new();
            reader.read_line(&mut req_line).expect("read request line");
            let doc: serde_json::Value = serde_json::from_str(&req_line).expect("parse request json");
            doc.get("id").and_then(|v| v.as_str()).expect("request id").to_owned()
        }

        #[test]
        fn audit12_runtime_exchange_rejects_oversized_response_line() {
            use std::io::Write;
            let dir = std::env::temp_dir().join(format!("audit12-orca-line-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("orca.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            // Only a ceiling for a hang: the refusal is by length, never by time.
            let hang = std::time::Duration::from_secs(60);
            // One line past the frame ceiling, made before the client's clock starts.
            let mut line = vec![b'x'; RUNTIME_LINE_MAX_BYTES + 1];
            line.push(b'\n');
            let srv = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let _ = stream.set_read_timeout(Some(hang));
                let _ = stream.set_write_timeout(Some(hang));
                read_request_id(&stream);
                let _ = stream.write_all(&line);
            });
            let meta = RuntimeMeta {
                endpoint: sock.to_string_lossy().into_owned(),
                token: "tok".into(),
                runtime_id: None,
            };
            let res = meta.exchange("status.get", None, None, hang.as_secs_f64());
            let _ = srv.join();
            let _ = std::fs::remove_dir_all(&dir);
            let failed = match res {
                Ok(_) => panic!("RuntimeMeta::exchange must reject oversized (>16 MiB) response lines instead of reading unboundedly, got Ok"),
                Err(f) => f,
            };
            assert_ne!(
                failed.err.code(),
                Some("runtime_timeout"),
                "oversized response line must fail as an oversized/invalid frame, not timeout: {:?}",
                failed.err
            );
            // Without the length check the line reads whole and fails as "invalid frame": name the oversize refusal.
            assert!(failed.err.to_string().contains("frame line exceeds"), "not the oversize refusal: {:?}", failed.err);
        }

        fn assert_total_deadline_across_non_reply_frames(tag: &str, filler: Vec<u8>) {
            use std::io::Write;
            use std::sync::mpsc;
            let dir = std::env::temp_dir().join(format!("audit12-orca-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("orca.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            let srv = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                let rid = read_request_id(&stream);
                for _ in 0..30 {
                    match stop_rx.recv_timeout(std::time::Duration::from_millis(45)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if stream.write_all(&filler).is_err() || stream.flush().is_err() {
                        return;
                    }
                }
                let mut reply = fleetd_infra::json::encode(&serde_json::json!({
                    "id": rid,
                    "ok": true,
                    "result": { "late": true },
                }))
                .expect("encode late reply");
                reply.push(b'\n');
                let _ = stream.write_all(&reply);
                let _ = stream.flush();
            });
            let meta = RuntimeMeta {
                endpoint: sock.to_string_lossy().into_owned(),
                token: "tok".into(),
                runtime_id: None,
            };
            let res = meta.exchange("status.get", None, None, 0.25);
            drop(stop_tx);
            let _ = srv.join();
            let _ = std::fs::remove_dir_all(&dir);
            let failed = match res {
                Ok(_) => panic!(
                    "RuntimeMeta::exchange must enforce total deadline (0.25s) across {tag} frames, got Ok"
                ),
                Err(f) => f,
            };
            assert_eq!(
                failed.err.code(),
                Some("runtime_timeout"),
                "expected runtime_timeout for {tag} deadline exhaustion, got: {:?}",
                failed.err
            );
        }

        #[test]
        fn audit12_runtime_exchange_enforces_total_deadline_across_keepalives() {
            let mut ka = fleetd_infra::json::encode(&serde_json::json!({ "_keepalive": true }))
                .expect("encode keepalive");
            ka.push(b'\n');
            assert_total_deadline_across_non_reply_frames("keepalive", ka);
        }

        #[test]
        fn audit12_runtime_exchange_enforces_total_deadline_across_blank_lines() {
            assert_total_deadline_across_non_reply_frames("blank", b"\n".to_vec());
        }
    }

    #[cfg(test)]
    mod cap_tests {
        use super::*;

        /// A settings double answering only what [`Orca::new`] reads.
        struct CapKeys(f64);
        impl Settings for CapKeys {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    "seats.orca_exe" => Ok(serde_json::json!("orca")),
                    "seats.host_timeout_s" => Ok(serde_json::json!(self.0)),
                    "seats.orca_place_order" => Ok(serde_json::json!(["home", "folder"])),
                    "seats.orca_pane_folder" => Ok(serde_json::json!("~/.fleet/orca-panes")),
                    "seats.orca_user_data" => Ok(serde_json::json!("")),
                    _ => Err(format!("{key} is not set")),
                }
            }
        }

        /// THE GUARD (NAMED UNBOUNDED): `Orca::cap` is the one timeout guard. `None` resolves to the
        /// configured cap, a supplied timeout clamps into `[0, cap]`, and a negative floors at zero.
        /// Moved here from tests/host_transport_teeth.rs when `cap_for_test` went: `cap` is private,
        /// visible in this module.
        #[test]
        fn the_timeout_guard_names_its_bound_and_never_waits_forever() {
            let orca = Orca::new(&CapKeys(12.0)).unwrap();
            // None is the configured cap, not infinity and not zero.
            assert_eq!(orca.cap(None), 12.0, "None did not resolve to the configured cap");
            // A larger supplied timeout clamps DOWN to the cap.
            assert_eq!(orca.cap(Some(99.0)), 12.0, "a larger timeout escaped the cap");
            // A smaller one is honoured.
            assert_eq!(orca.cap(Some(3.0)), 3.0);
            // A negative one floors at zero (a non-negative duration, never a wrap).
            assert_eq!(orca.cap(Some(-5.0)), 0.0);
        }
    }
}

pub mod tmux {
    use super::*;
    use crate::clock::{self, SharedClock};

    /// A pane is matched by the SESSION the process sits in (`leader`, the walk's own stat read), not by the process's
    /// pid: on tmux the pane runs a shell that leads the session and the seat's claude is a descendant of it in that
    /// same session, so a leader-pid match names no pane for the seat's own process. A pid that leads no session
    /// matches only a pane whose leader is that pid, as before.
    ///
    /// The list is read at first use, not at construction, so the resolver holds only `Vec<Pane>` — plain
    /// `Send + Sync` data — and never the pane host itself, whose `dyn PaneHost` is not `Sync` (the census
    /// walk shares the resolver across threads). It is read lazily because a walk that meets no process
    /// needing it (every environ carries `ORCA_TERMINAL_HANDLE`, as under Orca) must ask the host for no
    /// pane: the zero-pane-host-calls tooth (`duty2_state_trust_dialog`) reads construction-time lists as
    /// calls.
    pub fn census_pane_resolver(global: &std::path::Path, state_root: &std::path::Path) -> Option<crate::census::PaneResolver> {
        // The pane list is read lazily, at the resolver's first pid — not at construction — so a walk that
        // meets no process needing it (every environ carries `ORCA_TERMINAL_HANDLE`, as under Orca) asks the
        // host for no pane: the zero-pane-host-calls tooth (`duty2_state_trust_dialog`) reads a
        // construction-time list as a call. The list is read once and held as plain `Vec<Pane>` data for the
        // life of the resolver; a server that will not answer reads no pane (absent), never a wrong one.
        //
        // The resolver holds the duty's own paths (owned `PathBuf`; `DutyHostSettings` reads through a static
        // cache, so `&DutyHostSettings` is `Sync`), never the `Box<dyn PaneHost>` `detect` returns: `dyn
        // PaneHost` carries no `Sync`, so the census walk cannot share it across threads. At first use the
        // host is rebuilt from `seats.pane_host` and asked for its list; a host that will not rebuild or
        // answer reads no pane. `None` when no pane host is present here.
        let settings = crate::duty::DutyHostSettings { global, state_root };
        let (name, host) = super::detect(&settings).ok()?.filter(|(_, host)| host.present())?;
        let _ = host; // presence proved above; the resolver rebuilds the host by name at first use.
        let global = global.to_path_buf();
        let state_root = state_root.to_path_buf();
        let panes: std::sync::OnceLock<Vec<Pane>> = std::sync::OnceLock::new();
        Some(std::sync::Arc::new(move |pid: i32, session: Option<i32>| {
            let panes = panes.get_or_init(|| {
                let duty = crate::duty::DutyHostSettings { global: &global, state_root: &state_root };
                super::host_of(&duty, &name).ok().and_then(|h| h.list(None).ok()).unwrap_or_default()
            });
            let want = session.unwrap_or(pid);
            panes
                .iter()
                .find(|pane| pane.alive && pane.leader == Some(i64::from(want)))
                .map(|pane| pane.handle.clone())
        }))
    }

    /// `line` with the pane's own handle in its environment, under the one name the census proves a pane's owner by ([`crate::freezer::PANE_ENV`]).
    fn marked(handle: &str, line: &str) -> String {
        format!("export {}={}; {line}", crate::freezer::PANE_ENV, shlex_quote(handle))
    }

    /// The tmux adapter. The session prefix, exe and node are configuration.
    pub struct Tmux {
        exe: String,
        prefix: String,
        width: i64,
        height: i64,
        host_timeout_s: f64,
        node: Option<String>,
        node_ssh: String,
        node_timeout_s: f64,
        /// How long a new session is watched before its start is answered (`seats.tmux_start_settle_s`; 0 watches none).
        settle_s: f64,
        exit_wait_s: f64,
        node_bytes_max: i64,
        /// The clock a pane's quiet time is read against (the real one unless injected).
        clock: SharedClock,
        /// The `systemd-run` a new session starts under when a service runs this process, else `None`.
        scope_runner: Option<std::path::PathBuf>,
    }

pub const TMUX_SESSION_PREFIX: &str = "seat-";
const TMUX_WIDTH: i64 = 220;
const TMUX_HEIGHT: i64 = 50;
const TMUX_START_SETTLE_S: f64 = 1.5;

    impl Tmux {
        /// Build the adapter from settings; `node` reaches a node's tmux over its ssh alias.
        pub fn new(settings: &dyn Settings, node: Option<&str>) -> Result<Self, HostError> {
            Ok(Self {
                exe: settings.text("seats.tmux_exe")?,
                prefix: TMUX_SESSION_PREFIX.to_owned(),
                width: TMUX_WIDTH,
                height: TMUX_HEIGHT,
                host_timeout_s: settings.number("seats.host_timeout_s")?,
                node: node.map(str::to_owned),
                settle_s: TMUX_START_SETTLE_S,
                node_ssh: settings
                    .text("seats.node_census_ssh")
                    .unwrap_or_else(|_| "ssh".to_owned()),
                // One node resident census request timeout (2s).
                node_timeout_s: TMUX_NODE_CENSUS_TIMEOUT_DEFAULT_S,
                exit_wait_s: EXIT_WAIT_DEFAULT_S,
                node_bytes_max: NODE_CENSUS_BYTES_MAX_DEFAULT,
                clock: clock::system(),
                scope_runner: std::env::var_os("INVOCATION_ID").and_then(|_| which("systemd-run")),
            })
        }

        /// The same adapter starting sessions under `runner` (a `systemd-run`), whatever runs this process.
        #[cfg(test)]
        pub(crate) fn with_scope_runner(mut self, runner: &std::path::Path) -> Self {
            self.scope_runner = Some(runner.to_path_buf());
            self
        }

        /// The words that start a new session outside this process's unit: the first session starts the tmux server, which
        /// stays where it was started, so a service's stop would end every pane on it. A server already up is not moved,
        /// and the scope then ends with the call. Empty when no service runs this process or the user manager starts no
        /// scope.
        fn own_scope(&self) -> Vec<String> {
            let Some(runner) = &self.scope_runner else { return Vec::new() };
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            // systemd's default ends the whole scope, every window with it, when the kernel ends one program in it for want of
            // memory; before 253 it knows no other way for a scope and refuses the word.
            let words = |outlives: bool| -> Vec<String> {
                let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let unit = format!("--unit=fleet-tmux-{}-{seq}", std::process::id());
                std::iter::once(runner.to_string_lossy().into_owned())
                    .chain(["--user", "--scope", "--quiet", "--collect", "--expand-environment=no", &unit].map(str::to_owned))
                    .chain(outlives.then(|| "--property=OOMPolicy=continue".to_owned())).chain(["--".to_owned()])
                    .collect()
            };
            // Asked first with a command that does nothing: a failed start under it could not be told from tmux's own.
            let probe = |outlives: bool| {
                let probe = words(outlives);
                let mut cmd = std::process::Command::new(&probe[0]);
                cmd.args(&probe[1..]).arg("true");
                run_capped(&mut cmd, self.cap(None))
            };
            if probe(true).is_ok_and(|done| done.status.success()) { return words(true); }
            match probe(false) {
                Ok(done) if done.status.success() => words(false),
                got => {
                    let why = got.map_or_else(|e| e, |done| String::from_utf8_lossy(&done.stderr).trim().to_owned());
                    eprintln!("fleetd: tmux new-session: no scope of its own ({why}); a server it starts lives in this process's unit");
                    Vec::new()
                }
            }
        }

        pub fn session_name(&self, seat: &str) -> String {
            let mut out = String::with_capacity(self.prefix.len() + seat.len());
            out.push_str(&self.prefix);
            for c in seat.chars() {
                out.push(if c == '.' || c == ':' { '_' } else { c });
            }
            out
        }

        fn cap(&self, timeout: Option<f64>) -> f64 {
            let bound = match self.node {
                Some(_) => self.host_timeout_s.min(self.node_timeout_s),
                None => self.host_timeout_s,
            };
            match timeout {
                None => bound,
                Some(t) => t.max(0.0).min(bound),
            }
        }

        fn seat_of(start: &Start) -> Result<String, HostError> {
            let seat = start.seat.trim();
            let bad = seat.is_empty() || seat.chars().any(|c| c.is_whitespace() || c.is_control());
            if bad {
                return Err(HostError::refused(
                    "tmux new-session: the start names no seat (FLEET_CHAT_NAME), so no session name \
                     derives from it",
                ));
            }
            Ok(seat.to_owned())
        }

        fn label(&self, verb: &str) -> String {
            match &self.node {
                None => format!("tmux {verb}"),
                Some(node) => format!("tmux {verb} on {node}"),
            }
        }

        fn argv(
            &self,
            words: &[String],
            label: &str,
            allow_empty: bool,
        ) -> Result<Vec<String>, HostError> {
            match &self.node {
                None => {
                    let exe = which(&self.exe).ok_or_else(|| {
                        HostError::unreadable(format!(
                            "{label}: {:?} is not on PATH; set seats.tmux_exe",
                            self.exe
                        ))
                    })?;
                    let mut argv = vec![exe.to_string_lossy().into_owned()];
                    argv.extend(words.iter().cloned());
                    Ok(argv)
                }
                Some(node) => {
                    let remote: Vec<String> = std::iter::once(self.exe.clone()).chain(words.iter().cloned()).collect();
                    alias_argv(&self.node_ssh, node, &remote, allow_empty)
                        .map_err(|why| HostError::unreadable(format!("{label} on {node}: {why}")))
                }
            }
        }

        fn call(
            &self,
            words: &[&str],
            timeout: Option<f64>,
            allow_empty: bool,
        ) -> Result<String, HostError> {
            self.call_under(Vec::new(), words, timeout, allow_empty)
        }

        /// [`Tmux::call`] with `under` before tmux's own argv ([`Tmux::own_scope`]).
        fn call_under(
            &self,
            under: Vec<String>,
            words: &[&str],
            timeout: Option<f64>,
            allow_empty: bool,
        ) -> Result<String, HostError> {
            let label = self.label(words[0]);
            let mut argv = under;
            argv.extend(self.argv(
                &words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(),
                &label,
                allow_empty,
            )?);
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            cmd.stdin(std::process::Stdio::null());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            // The first new session starts the server, and every window of it keeps the signal mask this call starts with:
            // the one this process blocks for itself would hide a stop from all of them.
            if words[0] == "new-session" {
                fleetd_infra::proc::open_control_signals(&mut cmd);
            }
            let output = match run_capped(&mut cmd, self.cap(timeout)) {
                Ok(output) => output,
                Err(why) => return Err(HostError::unreadable(format!("{label}: {why}"))),
            };
            if self.node.is_some() && output.stdout.len() as i64 > self.node_bytes_max {
                return Err(HostError::unreadable(format!(
                    "{label}: node census response exceeded its byte bound"
                )));
            }
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            match output.status.code() {
                Some(0) => Ok(stdout),
                rc => Err(HostError::unreadable(format!(
                    "{label}: {}",
                    failed(rc.unwrap_or(-1), &stderr_or(&stdout, &stderr))
                ))),
            }
        }
    }

    const LIST_FIELDS: [&str; 8] = [
        "#{session_name}",
        "#{window_active}",
        "#{pane_active}",
        "#{pane_pid}",
        "#{pane_dead}",
        "#{window_activity}",
        "#{pane_current_command}",
        "#{pane_current_path}",
    ];

    /// Wait in seconds for a stopped proxy or pane process to exit (30 s).
    pub(crate) const EXIT_WAIT_DEFAULT_S: f64 = 30.0;
    const TMUX_NODE_CENSUS_TIMEOUT_DEFAULT_S: f64 = 2.0;

    /// Maximum response bytes decoded for a node resident census request (4 MiB).
    pub const NODE_CENSUS_BYTES_MAX_DEFAULT: i64 = 4_194_304;

    fn is_no_server(said: &str) -> bool {
        let low = said.to_ascii_lowercase();
        low.contains("no server running")
            || (low.contains("error connecting to") && low.contains("(no such file or directory)"))
    }

    fn agent_of(command: &str) -> Option<String> {
        let word = command.trim().rsplit('/').next().unwrap_or("").trim();
        let versioned = word.contains('.')
            && word
                .split('.')
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
        if word == "claude" || word == "claude.exe" || versioned {
            Some("claude".to_owned())
        } else {
            None
        }
    }

    fn row_from_line(line: &str, prefix: &str, now: f64) -> Result<Option<Pane>, HostError> {
        let parts: Vec<&str> = line.splitn(LIST_FIELDS.len(), ':').collect();
        if parts.len() != LIST_FIELDS.len() {
            return Err(HostError::unreadable(format!(
                "tmux list-panes: unparseable row {:?}",
                crate::pytext::clip(line, 200)
            )));
        }
        let (name, window_active, pane_active, pid, dead, activity, command, cwd) = (
            parts[0], parts[1], parts[2], parts[3], parts[4], parts[5], parts[6], parts[7],
        );
        if !name.starts_with(prefix) || (window_active, pane_active) != ("1", "1") {
            return Ok(None);
        }
        let alive = dead != "1";
        let leader = if alive { pid.parse::<i64>().ok() } else { None };
        let at = activity.parse::<i64>().ok().map(|at| at as f64);
        let quiet = at.map(|at| (now - at).max(0.0));
        Ok(Some(Pane {
            handle: name.to_owned(),
            title: Some(name[prefix.len()..].to_owned()),
            cwd: (!cwd.is_empty()).then(|| cwd.to_owned()),
            alive,
            leader,
            last_output_s: quiet,
            last_output_at: at,
            agent: if alive { agent_of(command) } else { None },
            command: alive.then(|| command.trim().to_owned()),
            ..Pane::default()
        }))
    }

    /// The session leader of `pid`, from `/proc/<pid>/stat`'s session field (field 6, after the comm's own
    /// parenthesised name). `None` when the pid has no stat to read, and the caller keeps what it had.
    fn session_of(pid: i64) -> Option<i64> {
        // fail-open-allow: a pid with no readable stat (gone, or another user's) keeps tmux's own pane_pid as the leader
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_whitespace().nth(3)?.parse::<i64>().ok().filter(|sid| *sid > 0)
    }

    impl PaneHost for Tmux {
        fn name(&self) -> &str {
            "tmux"
        }

        fn present(&self) -> bool {
            match &self.node {
                None => which(&self.exe).is_some(),
                Some(_) => which(&self.node_ssh).is_some(),
            }
        }

        fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            let format = LIST_FIELDS.join(":");
            self.list_rows(&self.every_pane(&format, timeout)?)
        }

        /// Every pane of the server, a person's own beside the seats': one standing in a room keeps it, whoever opened it.
        fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
            let bad = |line: &str| HostError::unreadable(format!("tmux list-panes: a pane names no folder ({:?})", crate::pytext::clip(line, 200)));
            let out = self.every_pane("#{pane_dead}:#{session_name}:#{pane_id}:#{pane_current_path}", None)?;
            out.lines().filter(|line| !line.is_empty()).map(|line| {
                let mut parts = line.splitn(4, ':');
                let (Some(dead), Some(name), Some(pane), Some(cwd)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return Err(bad(line)) };
                if cwd.is_empty() && dead != "1" { return Err(bad(line)); }
                Ok((format!("{name} {pane}"), (!cwd.is_empty()).then(|| cwd.to_owned())))
            }).collect()
        }

        fn start(&self, start: &Start) -> Result<String, HostError> {
            self.local_only("new-session")?;
            let seat = Self::seat_of(start)?;
            check_cwd(&start.cwd, "new-session")?;
            let name = self.session_name(&seat);
            let mut command = self.new_session_words(&name, start);
            if self.settle_s > 0.0 {
                // On the same queue as the new session, so a program that ends at once cannot close its window first.
                command.extend([";", "set-option", "-p", "-t", &format!("={name}:"), "remain-on-exit", "on"].map(str::to_owned));
            }
            let refs: Vec<&str> = command.iter().map(String::as_str).collect();
            self.call_under(self.own_scope(), &refs, None, false)?;
            if self.settle_s > 0.0 { self.still_open(&name)?; }
            Ok(name)
        }

        fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            let target = format!("={handle}:");
            let depth = format!("-{lines}");
            let shown = self.call(
                &["capture-pane", "-p", "-t", &target, "-S", &depth],
                None,
                true,
            )?;
            let mut kept: Vec<&str> = shown.split('\n').collect();
            while kept.last().is_some_and(|l| l.trim().is_empty()) {
                kept.pop();
            }
            let start = kept.len().saturating_sub(lines);
            Ok(kept[start..].join("\n"))
        }

        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let target = format!("={handle}:");
            if as_paste(self, handle, text, enter)? {
                let (buffer, text) = (format!("fleet-{handle}"), paste_words(text));
                // tmux would read a `;` at the end of a word as its own.
                let text = text.strip_suffix(';').map_or_else(|| text.clone(), |head| format!("{head}\\;"));
                self.call(&["set-buffer", "-b", &buffer, "--", &text, ";", "paste-buffer", "-p", "-d", "-b", &buffer, "-t", &target], None, false)?;
            } else if !text.is_empty() {
                self.call(&["send-keys", "-t", &target, "-l", "--", text], None, false)?;
            }
            if enter {
                self.call(&["send-keys", "-t", &target, "Enter"], None, false)?;
            }
            Ok(())
        }

        fn stop(&self, handle: &str) -> Result<(), HostError> {
            let target = format!("={handle}");
            self.call(&["kill-session", "-t", &target], None, false)
                .map(|_| ())
        }

        fn close_proven(&self, pane: &Pane) -> Result<(), HostError> {
            let leads = |row: &Generation| Some(row.leader) == pane.leader || self.node.is_none() && session_of(row.leader).is_some_and(|sid| Some(sid) == pane.leader);
            let (_, panes) = self.inventory()?.unwrap_or_default();
            let found: Vec<&Generation> = panes.iter().filter(|row| row.handle == pane.handle && !row.dead && leads(row)).collect();
            let [only] = found.as_slice() else {
                return Err(HostError::refused(format!("tmux: no one pane of {} is still led by the process that was proven; nothing was closed", pane.handle)));
            };
            // The marker first: closing a server's last pane ends the server, and it answers nothing after that.
            self.guarded(only, "kill-pane", &format!("display-message -p {ACCEPTED} ; {}", command_line(&["kill-pane", "-t", &only.pane_id]))).map(|_| ())
        }

        /// The proven pane alone: a window a person opened beside it stays.
        fn stop_owned(&self, pane: &Pane, _within_s: f64, _owns: &dyn Fn(i32, i32) -> bool) -> Result<Stopped, HostError> {
            self.close_proven(pane).map(|()| Stopped::Closed(String::new()))
        }

        /// A start makes a session of the seat's name. Another pane beside the seat's keeps that session after the seat's own
        /// is closed, and so does one that ended and is kept (`remain-on-exit`): the start would then fail with the seat
        /// down. Refused here, before anything is stopped, as is a server whose panes do not read; no server holds no name.
        fn place(&self, start: &Start, _prior: Option<&str>, _recorded: Option<&str>) -> Result<Option<String>, HostError> {
            let name = self.session_name(&start.seat);
            let read = self.inventory().or_else(|err| no_server_or(err, true))?;
            let holds: Vec<bool> = read.into_iter().flat_map(|(_, panes)| panes).filter(|p| p.handle == name).map(|p| p.dead).collect();
            if let [] | [false] = holds.as_slice() { return Ok(None); }
            let dead = holds.iter().filter(|dead| **dead).count();
            Err(HostError::refused(format!("tmux session {name} holds {} panes ({dead} of them ended and kept), and a start needs that name free: close or move the others (`tmux list-panes -s -t {name}` lists them)", holds.len())))
        }

        fn draft(&self, handle: &str) -> Option<Draft> {
            Some(self.draft_read(handle))
        }

        fn reads_composer(&self) -> bool {
            false
        }

        /// By the program's name, else by the box that stands on its screen: one that a wrapper started has the wrapper's name.
        fn pastes(&self, handle: &str) -> Result<bool, HostError> {
            let program = self.call(&["display-message", "-p", "-t", &format!("={handle}:"), "#{pane_current_command}"], None, false)?;
            Ok(program.trim() == "opencode" || super::orca::opencode_box(&self.tail(handle, super::SUBMIT_TAIL_LINES)?))
        }

        fn conditional_send(&self) -> bool {
            true
        }

        fn send_fold_input(
            &self,
            pane: &str,
            leader: i64,
            expected: &str,
            text: &str,
            enter: bool,
        ) -> Result<bool, HostError> {
            if !enter || pane.is_empty() || leader <= 0 {
                return Ok(false);
            }
            let (_, panes) = self.inventory()?.unwrap_or_default();
            let found: Vec<&Generation> = panes
                .iter()
                .filter(|row| row.handle == pane && !row.dead && row.leader == leader)
                .collect();
            let [only] = found.as_slice() else {
                return Ok(false);
            };
            match self.draft_read(pane)? {
                (held, DraftState::String) if held == expected => {}
                _ => return Ok(false),
            }
            if as_paste(self, pane, text, enter)? {
                let buffer = format!("fleet-{pane}");
                let set = command_line(&["set-buffer", "-b", &buffer, "--", &paste_words(text)]);
                let paste = command_line(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &only.pane_id]);
                self.guarded(only, "paste-buffer", &format!("{set} ; {paste} ; display-message -p {ACCEPTED}"))?;
            } else if !text.is_empty() {
                self.pane_command(only, &["send-keys", "-t", &only.pane_id, "-l", "--", text])?;
            }
            self.pane_command(only, &["send-keys", "-t", &only.pane_id, "Enter"])?;
            Ok(true)
        }

        fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> {
            self.local_only("respawn-pane")?;
            check_cwd(&start.cwd, "respawn-pane")?;
            let pane = self.live_pane(handle)?;
            self.respawn(&pane, start)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Generation {
        server: String,
        session_id: String,
        pane_id: String,
        leader: i64,
        pty: String,
        dead: bool,
        handle: String,
    }

    impl Generation {
        fn stamp(&self) -> String {
            format!(
                "{}|{}|{}|{}|{}|{}",
                self.server,
                self.session_id,
                self.pane_id,
                self.leader,
                self.pty,
                u8::from(self.dead)
            )
        }

        fn target(&self) -> String {
            format!("{}:.{}", self.session_id, self.pane_id)
        }
    }

    fn equals(fmt: &str, value: &str) -> String {
        let literal = value.replace('#', "##").replace(',', "#,").replace('}', "#}");
        format!("#{{==:{fmt},{literal}}}")
    }

    fn command_line(words: &[&str]) -> String {
        words
            .iter()
            .map(|word| {
                let quoted = shlex_quote(word);
                if word.starts_with('%') && quoted == *word {
                    format!("'{word}'")
                } else {
                    quoted
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    const ACCEPTED: &str = "ACCEPTED";
    const REFUSED: &str = "REFUSED";

    impl Tmux {
        fn pane_command(&self, pane: &Generation, words: &[&str]) -> Result<String, HostError> {
            self.guarded(pane, words[0], &format!("{} ; display-message -p {ACCEPTED}", command_line(words)))
        }

        /// `body`, whose last line of output is [`ACCEPTED`], run on tmux's own queue only while `pane` is the captured generation.
        fn guarded(&self, pane: &Generation, verb: &str, body: &str) -> Result<String, HostError> {
            let guard = format!(
                "#{{&&:{},{}}}",
                equals(GENERATION, &pane.stamp()),
                equals("#{session_name}", &pane.handle)
            );
            let target = pane.target();
            let refused = format!("display-message -p {REFUSED}");
            let out = self.call(&["if-shell", "-F", "-t", &target, &guard, body, &refused], None, false)?;
            let out = out.strip_suffix('\n').unwrap_or(&out);
            let (data, status) = out.rsplit_once('\n').unwrap_or(("", out));
            if status != ACCEPTED {
                return Err(HostError::refused(format!(
                    "tmux {verb}: captured {target} custody changed or is unknown"
                )));
            }
            Ok(data.to_owned())
        }

        fn local_only(&self, verb: &str) -> Result<(), HostError> {
            match &self.node {
                None => Ok(()),
                Some(node) => Err(HostError::refused(format!(
                    "tmux {verb} on {node}: a node's pane is started by its node's own relaunch \
                     (`fleet seat relaunch SEAT`), never from this box"
                ))),
            }
        }

        /// What `list-panes -a` says in `format`; no server running is no pane.
        ///
        /// A server that closes while it is asked (its last session just ended) says so and answers nothing. The next
        /// ask reads what is there now; one that keeps exiting stays an error.
        fn every_pane(&self, format: &str, timeout: Option<f64>) -> Result<String, HostError> {
            let ask = || self.call(&["list-panes", "-a", "-F", format], timeout, false);
            let closing = |r: &Result<String, HostError>| r.as_ref().is_err_and(|e| e.to_string().contains("server exited unexpectedly"));
            let mut said = ask();
            for _ in 0..2 {
                if !closing(&said) { break; }
                std::thread::sleep(std::time::Duration::from_millis(20));
                said = ask();
            }
            said.or_else(|err| no_server_or(err, true).map(|_: Option<()>| String::new()))
        }

        /// `exec` preserves both pid and session. Only a local pane's pid can be resolved in this host's
        /// `/proc`. For an SSH reply or an unreadable local stat, keep the pid tmux listed.
        fn list_rows(&self, out: &str) -> Result<Vec<Pane>, HostError> {
            let now = self.clock.now();
            let mut rows = Vec::new();
            let mut seen = BTreeSet::new();
            for line in out.split('\n') {
                if line.is_empty() {
                    continue;
                }
                let Some(row) = row_from_line(line, &self.prefix, now)? else {
                    continue;
                };
                if !seen.insert(row.handle.clone()) {
                    continue;
                }
                let leader = match self.node {
                    None => row.leader.and_then(session_of).or(row.leader),
                    Some(_) => row.leader,
                };
                rows.push(Pane { leader, ..row });
            }
            Ok(rows)
        }

        fn new_session_words(&self, name: &str, start: &Start) -> Vec<String> {
            vec![
                "new-session".to_owned(),
                "-d".to_owned(),
                "-s".to_owned(),
                name.to_owned(),
                "-c".to_owned(),
                start.cwd.clone(),
                "-x".to_owned(),
                self.width.to_string(),
                "-y".to_owned(),
                self.height.to_string(),
                marked(name, &start.line),
            ]
        }

        /// A start is "started" only if its program still runs `settle_s` after the pane opened; one that ended is closed,
        /// so the name is free, and said with its last line.
        fn still_open(&self, name: &str) -> Result<(), HostError> {
            std::thread::sleep(fleetd_infra::time::safe_duration_secs(self.settle_s));
            let target = format!("={name}:");
            // A look that does not answer proves nothing ended, so the start stands.
            let Ok(dead) = self.call(&["display-message", "-p", "-t", &target, "#{pane_dead}"], None, false) else { return Ok(()) };
            if dead.trim() != "1" {
                return self.call(&["set-option", "-p", "-t", &target, "remain-on-exit", "off"], None, false).map(|_| ());
            }
            // The whole screen: a program's few words stand at its top, tmux's own "Pane is dead" at its foot.
            let shown = self.tail(name, usize::try_from(self.height).unwrap_or(0) + 40).unwrap_or_default();
            let last = shown.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("Pane is dead")).unwrap_or("it printed nothing");
            let last = last.to_owned();
            self.stop(name)?;
            Err(HostError::refused(format!("its window closed as soon as it opened, so nothing runs in it; its last line: {last}")))
        }

        fn draft_read(&self, handle: &str) -> Draft {
            let target = format!("={handle}:");
            let out = self.call(
                &[
                    "display-message",
                    "-p",
                    "-t",
                    &target,
                    "#{cursor_y}",
                    ";",
                    "capture-pane",
                    "-p",
                    "-t",
                    &target,
                ],
                None,
                false,
            )?;
            let mut lines = out.split('\n');
            let row_raw = lines.next().unwrap_or("");
            let row: i64 = row_raw.trim().parse().map_err(|_| {
                HostError::unreadable("tmux display-message: the cursor row is unreadable")
            })?;
            let screen: Vec<&str> = lines.collect();
            if row < 0 || (row as usize) >= screen.len() {
                return Ok((String::new(), DraftState::String));
            }
            let whole = screen.join("\n");
            if let Some(boxed) = super::orca::screen_box(&whole) {
                return Ok((boxed, DraftState::String));
            }
            if super::claude_box_live(&whole) {
                return Ok((super::claude_box(&whole).unwrap_or_default().trim().to_owned(), DraftState::String));
            }
            Ok((screen[row as usize].trim_end().to_owned(), DraftState::String))
        }

        /// A live server with `exit-empty off` can hold no sessions, so `list-panes -a` errors instead of
        /// returning zero rows; emptiness is proven on the same queue as the stamp, and a list error is
        /// NEVER read as absence (`:349-358`).
        fn inventory(&self) -> Result<Option<(String, Vec<Generation>)>, HostError> {
            // `display-message -p "#{pid}|#{start_time}" ; if-shell -F "#{!=:#{S:#{session_id}},}" "<listing>"`.
            let listing = format!(
                "list-panes -a -F {}",
                shlex_quote(&format!("{GENERATION}|#{{session_name}}"))
            );
            let out = match self.call(
                &[
                    "display-message",
                    "-p",
                    "#{pid}|#{start_time}",
                    ";",
                    "if-shell",
                    "-F",
                    "#{!=:#{S:#{session_id}},}",
                    &listing,
                ],
                None,
                false,
            ) {
                Ok(out) => out,
                Err(err) => return no_server_or(err, false),
            };
            let mut lines = out.split('\n');
            let server = lines.next().unwrap_or("").trim_end();
            if !valid_server_stamp(server) {
                return Err(HostError::unreadable(
                    "tmux list-panes: server incarnation is unreadable",
                ));
            }
            let server = server.to_owned();
            let mut panes = Vec::new();
            let mut seen = BTreeSet::new();
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                let (prefix, sep, row) = match line.split_once(&format!("{server}|")) {
                    Some((prefix, rest)) => (prefix, true, rest),
                    None => ("", false, line),
                };
                let fields: Vec<&str> = row.splitn(6, '|').collect();
                if !prefix.is_empty() || !sep || fields.len() != 6 {
                    return Err(HostError::unreadable(
                        "tmux list-panes: unparseable custody row",
                    ));
                }
                let (sid, pane, pid, tty, dead, name) = (
                    fields[0], fields[1], fields[2], fields[3], fields[4], fields[5],
                );
                let key = (sid.to_owned(), pane.to_owned());
                if !valid_session_id(sid)
                    || !valid_pane_id(pane)
                    || !pid.chars().all(|c| c.is_ascii_digit())
                    || pid.is_empty()
                    || !(dead == "0" || dead == "1")
                    || name.is_empty()
                    || seen.contains(&key)
                {
                    return Err(HostError::unreadable(
                        "tmux list-panes: invalid or duplicate pane custody row",
                    ));
                }
                seen.insert(key);
                panes.push(Generation {
                    server: server.clone(),
                    session_id: sid.to_owned(),
                    pane_id: pane.to_owned(),
                    leader: pid.parse::<i64>().unwrap_or(0),
                    pty: tty.to_owned(),
                    dead: dead == "1",
                    handle: name.to_owned(),
                });
            }
            Ok(Some((server, panes)))
        }

        fn live_pane(&self, handle: &str) -> Result<Generation, HostError> {
            let (_, panes) = self.inventory()?.unwrap_or((String::new(), Vec::new()));
            let matches: Vec<&Generation> = panes
                .iter()
                .filter(|p| p.handle == handle && !p.dead && p.leader > 0)
                .collect();
            match matches.as_slice() {
                [only] if valid_tty(&only.pty) => Ok((*only).clone()),
                _ => Err(HostError::refused(format!(
                    "tmux: refusing to replace or type into {handle} (no unique live pane with proven \
                     generation)"
                ))),
            }
        }

        fn respawn(&self, pane: &Generation, start: &Start) -> Result<String, HostError> {
            self.call(
                &[
                    "respawn-pane",
                    "-t",
                    &pane.pane_id,
                    "-c",
                    &start.cwd,
                    &marked(&pane.handle, &start.line),
                ],
                None,
                false,
            )?;
            let deadline = crate::record::now_epoch() + self.exit_wait_s.max(0.0);
            loop {
                match self.inventory()? {
                    Some((server, fresh)) if server == pane.server => {
                        let now = fresh.iter().find(|p| {
                            p.session_id == pane.session_id
                                && p.pane_id == pane.pane_id
                                && p.handle == pane.handle
                                && !p.dead
                        });
                        if let Some(now) = now {
                            if now.leader > 0 && now.leader != pane.leader {
                                return Ok(pane.handle.clone());
                            }
                        }
                    }
                    _ => {
                        return Err(HostError::unreadable(
                            "tmux respawn-pane: server incarnation changed before confirming the new \
                             process",
                        ));
                    }
                }
                if crate::record::now_epoch() >= deadline {
                    return Err(HostError::unreadable(format!(
                        "tmux respawn-pane: {} ({}) did not prove a new process generation (old leader \
                         {:?})",
                        pane.handle, pane.pane_id, pane.leader
                    )));
                }
                sleep_short(0.05_f64.min((deadline - crate::record::now_epoch()).max(0.0)));
            }
        }
    }

    fn valid_server_stamp(stamp: &str) -> bool {
        match stamp.split_once('|') {
            Some((pid, start)) => positive_int(pid) && positive_int(start),
            None => false,
        }
    }

    fn positive_int(word: &str) -> bool {
        !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) && !word.starts_with('0')
    }

    fn valid_session_id(word: &str) -> bool {
        word.strip_prefix('$')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    }

    fn valid_pane_id(word: &str) -> bool {
        word.strip_prefix('%')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    }

    fn valid_tty(word: &str) -> bool {
        match word.strip_prefix("/dev/") {
            Some(rest) => {
                !rest.is_empty()
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "/.-_".contains(c))
            }
            None => false,
        }
    }

    const GENERATION: &str =
        "#{pid}|#{start_time}|#{session_id}|#{pane_id}|#{pane_pid}|#{pane_tty}|#{pane_dead}";

    /// `Ok(None)` when `err` is tmux's "no server" and `empty_is_absence`; else the error.
    fn no_server_or<T>(err: HostError, empty_is_absence: bool) -> Result<Option<T>, HostError> {
        if empty_is_absence {
            if let HostError::Unreadable(why) = &err {
                if is_no_server(why) {
                    return Ok(None);
                }
            }
        }
        Err(err)
    }

    fn check_cwd(cwd: &str, verb: &str) -> Result<(), HostError> {
        let at = std::path::Path::new(cwd);
        if cwd.is_empty() || !at.is_dir() || at.join(fleetd_infra::fs::GONE_ROOM).exists() {
            return Err(HostError::refused(format!(
                "tmux {verb}: {cwd} is not a folder on this host, so nothing was started"
            )));
        }
        Ok(())
    }

    pub fn slots() -> Slots {
        let mut slots = Slots::default();
        slots.programs.push("tmux");
        slots.sends.insert(
            "tmux",
            vec![
                vec!["send-keys"],
                vec!["paste-buffer"],
                vec!["send-prefix"],
            ],
        );
        slots.targets.insert("tmux", vec!["-t"]);
        slots.texts.insert("tmux", vec!["-l"]);
        slots.submits.insert("tmux", vec![]);
        slots
    }

    #[cfg(test)]
    mod cap_tests {
        use super::*;

        /// A settings double answering only what [`Tmux::new`] reads.
        struct CapKeys(f64);
        impl Settings for CapKeys {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    "seats.tmux_exe" => Ok(serde_json::json!("tmux")),
                    "seats.host_timeout_s" => Ok(serde_json::json!(self.0)),
                    _ => Err(format!("{key} is not set")),
                }
            }
        }

        /// THE GUARD (NAMED UNBOUNDED): `Tmux::cap` is the one timeout guard. `None` resolves to the
        /// configured cap, a supplied timeout clamps into `[0, cap]`, and a negative floors at zero.
        /// Moved here from tests/tmux_parity.rs when `cap_for_test` went: `cap` is private, visible
        /// in this module.
        #[test]
        fn the_timeout_guard_names_its_bound_and_never_waits_forever() {
            let host = Tmux::new(&CapKeys(12.0), None).unwrap();
            assert_eq!(host.cap(None), 12.0, "None did not resolve to the configured cap");
            assert_eq!(host.cap(Some(99.0)), 12.0, "a larger timeout escaped the cap");
            assert_eq!(host.cap(Some(3.0)), 3.0);
            assert_eq!(host.cap(Some(-5.0)), 0.0, "a negative cap wrapped");
        }
    }
}

pub mod headless {
    use super::*;
    use crate::clock::{self, SharedClock};

    const SHELL: &str = "/bin/sh";

    struct Record {
        pid: i64,
        start: Option<i64>,
        log: std::path::PathBuf,
    }

    #[derive(Clone)]
    struct ParsedPane {
        handle: String,
        title: Option<String>,
        cwd: Option<String>,
        pid: Option<i64>,
        start: Option<i64>,
        log: Option<String>,
    }

    const PANE_CACHE_MAX: usize = 4096;

    #[derive(Clone)]
    struct CachedPaneEntry {
        stamp: fleetd_infra::filecache::FileStamp,
        parsed: ParsedPane,
        proven_dead: bool,
        tick: u64,
    }

    #[derive(Default)]
    struct PaneCache {
        tick: u64,
        entries: std::collections::HashMap<std::path::PathBuf, CachedPaneEntry>,
    }

    static HEADLESS_PANE_CACHE: std::sync::OnceLock<std::sync::Mutex<PaneCache>> = std::sync::OnceLock::new();

    #[cfg(test)]
    std::thread_local! {
        pub(crate) static PANE_JSON_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn pane_cache() -> &'static std::sync::Mutex<PaneCache> {
        HEADLESS_PANE_CACHE.get_or_init(|| {
            std::sync::Mutex::new(PaneCache::default())
        })
    }

    fn read_pane_cached(path: &std::path::Path) -> Option<ParsedPane> {
        read_pane_entry_cached(path).map(|(parsed, _, _)| parsed)
    }

    fn read_pane_entry_cached(
        path: &std::path::Path,
    ) -> Option<(ParsedPane, bool, Option<fleetd_infra::filecache::FileStamp>)> {
        let stamp = fleetd_infra::filecache::FileStamp::of_file(path)?;
        let settled = stamp.settled();
        if settled {
            if let Ok(mut guard) = pane_cache().lock() {
                if guard.entries.get(path).is_some_and(|e| e.stamp == stamp) {
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    if let Some(entry) = guard.entries.get_mut(path) {
                        entry.tick = tick;
                        return Some((entry.parsed.clone(), entry.proven_dead, Some(stamp)));
                    }
                }
            }
        }
        let bytes = fleetd_infra::filecache::read_bounded(path, 1 << 20).ok()?;
        #[cfg(test)]
        PANE_JSON_DECODES.with(|c| c.set(c.get() + 1));
        let record = fleetd_infra::json::decode::<serde_json::Value>(&bytes).ok()?;
        let parsed = ParsedPane {
            handle: record.get("handle").and_then(|v| v.as_str()).unwrap_or_default().to_owned(),
            title: record.get("title").and_then(|v| v.as_str()).map(str::to_owned),
            cwd: record.get("cwd").and_then(|v| v.as_str()).map(str::to_owned),
            pid: record.get("pid").and_then(|v| v.as_i64()),
            start: record.get("start").and_then(|v| v.as_i64()),
            log: record.get("log").and_then(|v| v.as_str()).map(str::to_owned),
        };
        let mut cached_stamp = None;
        if settled && fleetd_infra::filecache::FileStamp::of_file(path) == Some(stamp) {
            if let Ok(mut guard) = pane_cache().lock() {
                if !guard.entries.contains_key(path) && guard.entries.len() >= PANE_CACHE_MAX {
                    if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                        guard.entries.remove(&oldest);
                    }
                }
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                guard.entries.insert(
                    path.to_path_buf(),
                    CachedPaneEntry { stamp, parsed: parsed.clone(), proven_dead: false, tick },
                );
                cached_stamp = Some(stamp);
            }
        }
        Some((parsed, false, cached_stamp))
    }

    fn mark_pane_proven_dead(path: &std::path::Path, stamp: fleetd_infra::filecache::FileStamp) {
        if let Ok(mut guard) = pane_cache().lock() {
            if let Some(entry) = guard.entries.get_mut(path) {
                if entry.stamp == stamp {
                    entry.proven_dead = true;
                }
            }
        }
    }

    fn safe_handle_filename(handle: &str) -> bool {
        !handle.is_empty() && handle != "." && handle != ".." && !handle.contains(['/', '\\', '\0'])
    }

    /// Default timeout for transient service launcher calls when `seats.host_timeout_s` is absent.
    const UNIT_TIMEOUT_DEFAULT_S: f64 = 15.0;

    /// Transient user-systemd runner `(systemd-run, systemctl)` used when `Headless` runs inside a
    /// resident systemd service so headless panes live in `agents-<seat>.slice` (or `agents.slice`)
    /// and are reaped by `systemd --user` instead of billing live and reaped I/O to the resident.
    #[derive(Clone, Debug)]
    struct ServiceRunner {
        systemd_run: std::path::PathBuf,
        systemctl: std::path::PathBuf,
        forced: bool,
    }

    /// Fold a seat name into its `agents-<fold>.slice` unit name (matching `freezer::fold_seat`);
    /// an empty or punctuation-only seat falls back to `agents.slice`.
    pub(super) fn headless_slice(seat: &str) -> String {
        let folded: String = seat
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .collect();
        if folded.trim_matches('_').is_empty() {
            "agents.slice".to_owned()
        } else {
            format!("agents-{folded}.slice")
        }
    }

    /// Whether `/proc/self/cgroup` shows this process running directly inside a resident `.service`
    /// unit (not inside `agents.slice`, `fleet-checks.slice`, or a `.scope` job).
    pub(super) fn running_in_resident_service(cgroup_text: &str) -> bool {
        cgroup_text.lines().any(|line| {
            let Some(path) = line.strip_prefix("0::") else { return false };
            path.ends_with(".service")
                && !path.contains("/agents.slice/")
                && !path.contains("/fleet-checks.slice/")
        })
    }

    fn detect_service_runner(env: &impl Fn(&str) -> Option<String>) -> Option<ServiceRunner> {
        let inv = env("INVOCATION_ID")?;
        if inv.trim().is_empty() {
            return None;
        }
        let raw = fleetd_infra::fs::read_regular(std::path::Path::new("/proc/self/cgroup")).ok()?;
        let cgroup = String::from_utf8_lossy(&raw);
        if !running_in_resident_service(&cgroup) {
            return None;
        }
        let (systemd_run, systemctl) = which("systemd-run").zip(which("systemctl"))?;
        Some(ServiceRunner { systemd_run, systemctl, forced: false })
    }

    /// The headless adapter.
    pub struct Headless {
        panes: std::path::PathBuf,
        /// The clock a pane's quiet time is read against (the real one unless injected).
        clock: SharedClock,
        /// The procfs root the pid guard reads: `/proc`, or a fake estate's (as [`crate::census::RealProc`]'s `root`).
        pub proc: std::path::PathBuf,
        /// Transient service runner when launched from a resident systemd service (or injected in tests).
        service_runner: Option<ServiceRunner>,
        /// Bound on `systemd-run` / `systemctl` calls (`seats.host_timeout_s`, else `UNIT_TIMEOUT_DEFAULT_S`).
        unit_timeout_s: f64,
    }

    impl Headless {
        /// Build the adapter from settings; the state root is `seats.headless_state_root` when set, else
        /// `seats.state_root`, else the process's own `FLEETD_STATE_ROOT` (the staging template sets it and
        /// neither setting is shipped). An empty root is a refusal, never a default: a caller with none of
        /// the three is refused, and the panes never land in a guessed shared folder.
        pub fn new(settings: &dyn Settings) -> Result<Self, HostError> {
            Self::new_with_env(settings, |key| std::env::var(key).ok())
        }

        /// Same as [`Self::new`], reading environment fallbacks (`FLEETD_STATE_ROOT`) through `env`
        /// rather than the process environment.
        pub fn new_with_env(
            settings: &dyn Settings,
            env: impl Fn(&str) -> Option<String>,
        ) -> Result<Self, HostError> {
            let non_empty = |key: &str| {
                settings
                    .text(key)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            };
            let root = non_empty("seats.headless_state_root")
                .or_else(|| state_root_word(settings, &env))
                .ok_or_else(|| {
                    HostError::refused(
                        "the headless host keeps its panes under a state root, and this caller has none",
                    )
                })?;
            let unit_timeout_s = settings
                .number("seats.host_timeout_s")
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(UNIT_TIMEOUT_DEFAULT_S);
            Ok(Self {
                panes: std::path::Path::new(&root).join("panes"),
                clock: clock::system(),
                proc: std::path::PathBuf::from("/proc"),
                service_runner: detect_service_runner(&env),
                unit_timeout_s,
            })
        }

        /// The same adapter starting headless panes as transient user services through `systemd_run`
        /// and `systemctl`, whatever runs this process.
        #[cfg(test)]
        pub(crate) fn with_service_runner(
            mut self,
            systemd_run: &std::path::Path,
            systemctl: &std::path::Path,
        ) -> Self {
            self.service_runner = Some(ServiceRunner {
                systemd_run: systemd_run.to_path_buf(),
                systemctl: systemctl.to_path_buf(),
                forced: true,
            });
            self
        }

        fn stop_unit(&self, runner: &ServiceRunner, unit_svc: &str) {
            let mut stop = std::process::Command::new(&runner.systemctl);
            stop.args(["--user", "stop", unit_svc]);
            let _ = run_capped(&mut stop, self.unit_timeout_s);
        }

        /// Returns `Ok(Some((pid, born)))` when started via systemd, `Ok(None)` when `systemd-run` failed
        /// before starting the unit (caller falls back to direct child spawn), or `Err` when the unit started
        /// but its PID/start-time could not be verified (unit is stopped so nothing runs unrecorded).
        fn start_transient_service(
            &self,
            runner: &ServiceRunner,
            handle: &str,
            log: &std::path::Path,
            start: &Start,
        ) -> Result<Option<(i64, Option<i64>)>, HostError> {
            let resolve = |p: &std::path::Path| -> Option<std::path::PathBuf> {
                if p.is_absolute() {
                    Some(p.to_path_buf())
                } else {
                    std::env::current_dir().ok().map(|cwd| cwd.join(p))
                }
            };
            let Some(log_abs) = resolve(log) else { return Ok(None) };
            let Some(cwd_abs) = resolve(std::path::Path::new(&start.cwd)) else { return Ok(None) };
            let slice = headless_slice(&start.seat);
            let unit = format!("fleet-headless-{handle}");
            let unit_svc = format!("{unit}.service");

            let mut sr = std::process::Command::new(&runner.systemd_run);
            sr.args(["--user", "--collect", "--quiet", "--expand-environment=no"]);
            if std::env::var_os("PATH").is_some() {
                sr.arg("--setenv=PATH");
            }
            sr.arg(format!("--setenv={}={handle}", crate::census::HEADLESS_HANDLE_ENV))
                .arg(format!("--slice={slice}"))
                .arg(format!("--unit={unit}"))
                .arg(format!("--working-directory={}", cwd_abs.display()))
                .args([
                    "-p", "Type=exec",
                    "-p", "StandardInput=null",
                    "-p", &format!("StandardOutput=append:{}", log_abs.display()),
                    "-p", &format!("StandardError=append:{}", log_abs.display()),
                    "-p", "KillMode=control-group",
                    "-p", "OOMPolicy=continue",
                    "--",
                    SHELL,
                    "-c",
                    &start.line,
                ]);
            match run_capped(&mut sr, self.unit_timeout_s) {
                Ok(done) if done.status.success() => {}
                Ok(done) => {
                    let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
                    eprintln!("fleetd: headless start: no transient service ({why}); falling back to direct child");
                    return Ok(None);
                }
                Err(why) => {
                    if why.contains("timed out") {
                        self.stop_unit(runner, &unit_svc);
                    }
                    eprintln!("fleetd: headless start: no transient service ({why}); falling back to direct child");
                    return Ok(None);
                }
            }

            let mut show = std::process::Command::new(&runner.systemctl);
            show.args(["--user", "show", "-p", "MainPID,ExecMainPID", "--value", &unit_svc]);
            let shown = match run_capped(&mut show, self.unit_timeout_s) {
                Ok(done) if done.status.success() => done.stdout,
                Ok(done) => {
                    self.stop_unit(runner, &unit_svc);
                    let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
                    return Err(HostError::unreadable(format!(
                        "headless pane {handle} started in {unit_svc} but systemctl show failed ({why}), so it was stopped unrecorded"
                    )));
                }
                Err(why) => {
                    self.stop_unit(runner, &unit_svc);
                    return Err(HostError::unreadable(format!(
                        "headless pane {handle} started in {unit_svc} but systemctl show failed ({why}), so it was stopped unrecorded"
                    )));
                }
            };
            let pid = String::from_utf8_lossy(&shown)
                .lines()
                .filter_map(|l| l.trim().parse::<i64>().ok())
                .find(|&p| p > 0)
                .unwrap_or(0);
            let born = if pid > 0 {
                match self.starttime(pid) {
                    Ok(born) => born,
                    Err(why) => {
                        self.stop_unit(runner, &unit_svc);
                        return Err(HostError::unreadable(format!(
                            "headless pane {handle} started but {why}, so it was stopped unrecorded"
                        )));
                    }
                }
            } else {
                None
            };
            Ok(Some((pid, born)))
        }


        fn starttime(&self, pid: i64) -> Result<Option<i64>, String> {
            use crate::lifecycle::{StatRead, StatSource};
            match crate::lifecycle::RealStat::at(&self.proc).stat(pid) {
                StatRead::Read(birth) => i64::try_from(birth.starttime).map(Some).map_err(|_| format!("pid {pid}'s start time is out of range")),
                StatRead::Gone => Ok(None),
                StatRead::Unread => Err(format!("{}/{pid}/stat would not read", self.proc.display())),
            }
        }

        fn record(&self, handle: &str) -> Result<Record, HostError> {
            let bad = || HostError::unreadable(format!("headless pane record {handle} is unreadable"));
            let to_record = |parsed: ParsedPane| -> Result<Record, HostError> {
                let pid = parsed.pid.ok_or_else(bad)?;
                let log = parsed.log.ok_or_else(bad)?;
                Ok(Record { pid, start: parsed.start, log: std::path::PathBuf::from(log) })
            };
            if safe_handle_filename(handle) {
                let direct = self.panes.join(format!("{handle}.json"));
                if let Some(parsed) = read_pane_cached(&direct) {
                    if parsed.handle == handle {
                        return to_record(parsed);
                    }
                }
            }
            let names = match std::fs::read_dir(&self.panes) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(HostError::not_found(format!("no pane {handle}")))
                }
                Err(err) => {
                    return Err(HostError::unreadable(format!(
                        "headless pane records under {} are unreadable: {err}",
                        self.panes.display()
                    )))
                }
            };
            for entry in names.flatten() {
                if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(parsed) = read_pane_cached(&entry.path()) else { continue };
                if parsed.handle != handle {
                    continue;
                }
                return to_record(parsed);
            }
            Err(HostError::not_found(format!("no pane {handle}")))
        }

        /// Whether `handle` is alive in this headless pane host without scanning sibling pane records.
        pub fn pane_alive(&self, handle: &str) -> Result<bool, HostError> {
            match self.record(handle) {
                Ok(rec) => match rec.start {
                    Some(start) => Ok(self
                        .starttime(rec.pid)
                        .map_err(|why| {
                            HostError::unreadable(format!(
                                "headless pane {handle}: {why}, so whether it is alive is UNKNOWN"
                            ))
                        })?
                        == Some(start)),
                    None => Ok(false),
                },
                Err(HostError::NotFound(_)) => Ok(false),
                Err(err) => Err(err),
            }
        }
    }

    /// Single-handle liveness lookup against the headless host configured by `settings`.
    pub fn pane_alive(settings: &dyn Settings, handle: &str) -> Result<bool, HostError> {
        Headless::new(settings)?.pane_alive(handle)
    }

    impl PaneHost for Headless {
        fn name(&self) -> &str {
            "headless"
        }

        fn present(&self) -> bool {
            true
        }

        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            let names = match std::fs::read_dir(&self.panes) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(err) => {
                    return Err(HostError::unreadable(format!(
                        "headless pane records under {} are unreadable: {err}",
                        self.panes.display()
                    )))
                }
            };
            let now = self.clock.now();
            let mut rows = Vec::new();
            for entry in names.flatten() {
                let entry_path = entry.path();
                if entry_path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                // fail-open-allow: a row that would not read is skipped from the display list only
                let Some((parsed, proven_dead, settled_stamp)) = read_pane_entry_cached(&entry_path) else { continue };
                let handle = parsed.handle;
                let pid = parsed.pid;
                let start = parsed.start;
                let real_proc = self.proc == std::path::Path::new("/proc");
                let alive = if real_proc && proven_dead {
                    false
                } else {
                    match (pid, start) {
                        (Some(pid), Some(start)) => {
                            let is_alive = self.starttime(pid).map_err(|why| HostError::unreadable(format!("headless pane {handle}: {why}, so whether it is alive is UNKNOWN")))? == Some(start);
                            if !is_alive && real_proc {
                                if let Some(stamp) = settled_stamp {
                                    mark_pane_proven_dead(&entry_path, stamp);
                                }
                            }
                            is_alive
                        }
                        _ => false,
                    }
                };
                let at = parsed
                    .log
                    .as_deref()
                    .and_then(|log| std::fs::metadata(log).ok())
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|at| at.as_secs_f64());
                let quiet = at.map(|at| now - at).filter(|age| *age >= 0.0);
                rows.push(Pane {
                    handle,
                    title: parsed.title,
                    cwd: parsed.cwd,
                    alive,
                    leader: alive.then_some(pid).flatten(),
                    last_output_s: quiet,
                    last_output_at: at,
                    ..Pane::default()
                });
            }
            rows.sort_by(|a, b| a.handle.cmp(&b.handle));
            Ok(rows)
        }

        fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
            let names = match std::fs::read_dir(&self.panes) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(_) => return Err(HostError::unreadable("headless pane custody is unreadable")),
            };
            let mut rows = Vec::new();
            let mut seen = BTreeSet::new();
            for entry in names.flatten() {
                if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let bad = || HostError::unreadable("headless pane custody is unreadable");
                let bytes = fleetd_infra::fs::read_regular(&entry.path()).map_err(|_| bad())?;
                let record = fleetd_infra::json::decode::<serde_json::Value>(&bytes).map_err(|_| bad())?;
                let handle = record.get("handle").and_then(|v| v.as_str()).ok_or_else(bad)?;
                let cwd = record.get("cwd").and_then(|v| v.as_str()).ok_or_else(bad)?;
                if handle.is_empty() || !cwd.starts_with('/') || !seen.insert(handle.to_owned()) {
                    return Err(bad());
                }
                rows.push((handle.to_owned(), Some(cwd.to_owned())));
            }
            Ok(rows)
        }

        // writes: fleet's own
        fn start(&self, start: &Start) -> Result<String, HostError> {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.panes)
                .map_err(|err| {
                    HostError::unreadable(format!(
                        "headless pane root {} not created: {err}",
                        self.panes.display()
                    ))
                })?;
            let minted = fleetd_infra::crypto::random_bytes::<16>()
                .map_err(|err| HostError::unreadable(format!("headless handle not minted: {err}")))?;
            let handle = format!("pane_{}", fleetd_infra::crypto::hex_encode(&minted));
            let log = self.panes.join(format!("{handle}.log"));
            use std::os::unix::fs::OpenOptionsExt;
            let mut log_opts = std::fs::OpenOptions::new();
            log_opts.create(true).append(true).mode(0o600);
            let out = fleetd_infra::fs::open_no_follow(&log, &mut log_opts, false)
                .map_err(|err| {
                    HostError::unreadable(format!("headless log {} not opened: {err}", log.display()))
                })?;
            let isolated = match self
                .service_runner
                .as_ref()
                .filter(|r| r.forced || self.proc == std::path::Path::new("/proc"))
            {
                Some(runner) => self.start_transient_service(runner, &handle, &log, start)?,
                None => None,
            };
            let (pid, born) = if let Some((pid, born)) = isolated {
                drop(out);
                (pid, born)
            } else {
                let errs = out.try_clone().map_err(|err| {
                    HostError::unreadable(format!("headless log {} not shared: {err}", log.display()))
                })?;
                let mut cmd = std::process::Command::new(SHELL);
                cmd.arg("-c")
                    .arg(&start.line)
                    .current_dir(&start.cwd)
                    .env(crate::census::HEADLESS_HANDLE_ENV, &handle)
                    .stdin(std::process::Stdio::null())
                    .stdout(out)
                    .stderr(errs);
                let mut child = fleetd_infra::proc::spawn_new_session(&mut cmd).map_err(|err| {
                    HostError::unreadable(format!(
                        "headless pane not started in {}: {err}",
                        start.cwd
                    ))
                })?;
                let pid = i64::from(child.id());
                // The record's start time is the stop guard's whole proof, so a stat that would not read records no pane:
                // the child is stopped and the start refused, never written with a null start that `stop` reads as a match.
                let born = match self.starttime(pid) {
                    Ok(born) => born,
                    Err(why) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(HostError::unreadable(format!("headless pane {handle} started but {why}, so it was stopped unrecorded")));
                    }
                };
                let _ = std::thread::Builder::new()
                    .name("pane-reap".to_owned())
                    .spawn(move || {
                        let _ = fleetd_infra::dutyio::fold("pane-reap", || child.wait());
                    });
                (pid, born)
            };
            let row = serde_json::json!({
                "handle": &handle,
                "title": &start.title,
                "cwd": &start.cwd,
                "pid": pid,
                "start": born,
                "log": log.to_string_lossy(),
            });
            let bytes = fleetd_infra::json::encode(&row).map_err(|err| {
                HostError::unreadable(format!("headless pane record not encoded: {err}"))
            })?;
            fleetd_infra::fs::replace_atomic(
                &self.panes.join(format!("{handle}.json")),
                &bytes,
                fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
            )
            .map_err(|err| {
                HostError::unreadable(format!("headless pane record {handle} not written: {err}"))
            })?;
            Ok(handle)
        }

        fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            use std::io::{Read, Seek, SeekFrom};
            const TAIL_MAX_BYTES: u64 = 64 * 1024;
            let record = self.record(handle)?;
            let read_tail = |path: &std::path::Path| -> std::io::Result<(Vec<u8>, bool)> {
                let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
                let meta = file.metadata()?;
                if !meta.is_file() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
                }
                let offset = meta.len().saturating_sub(TAIL_MAX_BYTES);
                if offset > 0 { file.seek(SeekFrom::Start(offset))?; }
                let mut raw = Vec::new();
                file.take(TAIL_MAX_BYTES).read_to_end(&mut raw)?;
                Ok((raw, offset > 0))
            };
            let (raw, cut) = read_tail(&record.log).map_err(|err| {
                HostError::unreadable(format!("headless tail of {handle}: log {} would not read: {err}", record.log.display()))
            })?;
            let slice = if cut { raw.iter().position(|&b| b == b'\n').map_or(&raw[..], |i| &raw[i + 1..]) } else { &raw[..] };
            let text = String::from_utf8_lossy(slice);
            let all = fleetd_infra::attribution::py_splitlines(&text);
            let start = if lines == 0 { 0 } else { all.len().saturating_sub(lines) };
            Ok(all[start..].join("\n"))
        }

        fn send(&self, handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> {
            self.record(handle)?;
            Err(HostError::refused(format!(
                "a headless pane reads no typed input: its stdin is closed at start, so {handle} takes no send; a chat message to its seat starts its next turn"
            )))
        }

        /// The pane's own recorded process, alive under its recorded start time: this host started it as the group leader
        /// [`PaneHost::stop`] signals. Unnamed, `fleet seat stop` refused every headless seat.
        fn custody_leader(&self, pane: &Pane, _owns: &dyn Fn(i32, i32) -> bool) -> Result<Option<i64>, HostError> {
            let record = self.record(&pane.handle)?;
            let alive = record.start.is_some() && self.starttime(record.pid).map_err(HostError::unreadable)? == record.start;
            Ok(alive.then_some(record.pid))
        }

        fn vouches(&self, pane: &Pane) -> bool {
            pane.leader.is_some() && self.custody_leader(pane, &|_, _| false).is_ok_and(|leader| leader == pane.leader)
        }

        fn stop(&self, handle: &str) -> Result<(), HostError> {
            // Require positive recorded identity (never treat `(None, None)` as equality) and hold a
            // kernel `pidfd` across `/proc/<pid>/stat` verification into `pidfd_send_signal` with
            // `PIDFD_SIGNAL_PROCESS_GROUP`, so no numeric PID/PGID is signaled and PID reuse cannot
            // retarget the signal.
            let record = self.record(handle)?;
            let pid = u32::try_from(record.pid).ok().filter(|&p| p > 1).ok_or_else(|| {
                HostError::unreadable(format!(
                    "headless stop of {handle}: invalid pid {}",
                    record.pid
                ))
            })?;
            let Some(recorded_start) = record.start else {
                return Err(HostError::refused(format!(
                    "headless stop of {handle}: pane record has no start time; refusing to signal pid {pid}"
                )));
            };
            // The identity guards above first (a pid past 1, a recorded start); then the seam read, failing closed.
            let unknown = |why| HostError::unreadable(format!("headless stop of {handle}: {why}, so whether pid {pid} is still this pane is UNKNOWN and no signal was sent"));
            if self.starttime(record.pid).map_err(unknown)? != Some(recorded_start) {
                return Ok(());
            }
            match fleetd_infra::proc::terminate_group_if_same(pid, recorded_start) {
                Ok(
                    fleetd_infra::proc::GroupSignalOutcome::Signaled
                    | fleetd_infra::proc::GroupSignalOutcome::Skipped,
                ) => Ok(()),
                Ok(fleetd_infra::proc::GroupSignalOutcome::NotGroupLeader) => {
                    Err(HostError::refused(format!(
                        "headless stop of {handle}: pid {pid} is not its own process-group leader"
                    )))
                }
                Err(err) => Err(HostError::unreadable(format!(
                    "headless stop of {handle}: failed to signal pid {pid}: {err}"
                ))),
            }
        }
    }

    /// The adapter's CLI slots: a headless pane has no CLI, so the slots are empty.
    pub fn slots() -> Slots {
        Slots::default()
    }
}

pub(crate) use fleetd_infra::cv::{which, which_on};

pub mod keys {
    use super::{HostError, PaneHost};

    pub const KEYS: [(&str, &[u8]); 6] = [
        ("ctrl+b", b"\x02"), ("esc", b"\x1b"), ("esc-esc", b"\x1b\x1b"), ("enter", b"\r"),
        ("up", crate::cliprompt::UP.as_bytes()), ("down", crate::cliprompt::DOWN.as_bytes()),
    ];
    pub const TURN_ENDING: [&str; 2] = ["esc", "esc-esc"];

    pub fn name_of(name: &str) -> String {
        name.trim().to_lowercase()
    }

    pub fn key_bytes(name: &str) -> Option<&'static [u8]> {
        let name = name_of(name);
        KEYS.iter().find(|(k, _)| *k == name).map(|(_, bytes)| *bytes)
    }

    /// `name` as a person reads it on a button: "Up", "Esc Esc", "Ctrl+B".
    pub fn word(name: &str) -> String {
        let cap = |part: &str| part.split_at_checked(1).map_or_else(String::new, |(head, rest)| head.to_uppercase() + rest);
        name_of(name).split('-').map(|key| key.split('+').map(cap).collect::<Vec<_>>().join("+")).collect::<Vec<_>>().join(" ")
    }

    pub fn is_turn_ending(name: &str) -> bool {
        TURN_ENDING.contains(&name_of(name).as_str())
    }

    /// The one turn-ending key a CLI's own question takes: Escape dismisses the question (Claude Code's exit dialog backs out
    /// with the exit not taken), and no turn runs while it shows.
    pub const DISMISS: &str = "esc";

    pub fn refused_here(name: &str, at_question: bool) -> bool {
        is_turn_ending(name) && !(at_question && name_of(name) == DISMISS)
    }

    /// One byte, one character (`keys.text_of`, latin-1): 0x02 goes back on the wire as 0x02, never two UTF-8 bytes.
    pub fn text_of(data: &[u8]) -> String {
        data.iter().map(|b| char::from(*b)).collect()
    }

    pub fn type_key(host: &dyn PaneHost, handle: &str, data: &[u8]) -> Result<(), HostError> {
        host.send(handle, &text_of(data), false)
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn sleep_short_and_run_capped_handle_non_finite_and_huge_secs() {
        sleep_short(f64::INFINITY);
        sleep_short(f64::NAN);
        let mut cmd = std::process::Command::new("/bin/true");
        assert!(run_capped(&mut cmd, 1e30).is_ok());
    }
}

#[cfg(test)]
mod typing_tests {
    use super::*;

    struct Keys(std::path::PathBuf);
    impl Settings for Keys {
        fn get(&self, key: &str) -> Result<serde_json::Value, String> {
            match key {
                "seats.headless_state_root" => Ok(serde_json::json!(self.0.join("hl").to_string_lossy())),
                _ => Err(format!("{key} is not set")),
            }
        }
        fn typed_record(&self) -> Option<std::path::PathBuf> {
            Some(self.0.clone())
        }
    }

    /// A session a service starts goes into a scope of its own, so the service's stop never ends the tmux server; with no
    /// scope to be had it starts as before.
    #[test]
    fn a_new_tmux_session_starts_in_a_scope_of_its_own() {
        for works in [true, false] {
            let dir = std::env::temp_dir().join(format!("tmux-scope-{works}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = |name: &str, body: String| {
                let path = dir.join(name);
                let body = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}.calls'\n{body}", path.display());
                fleetd_infra::fs::replace_unsynced(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
                path
            };
            let tmux = script("tmux", "exit 0\n".to_owned());
            let runner = script("systemd-run", if works { "while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n" } else { "exit 1\n" }.to_owned());
            let keys: std::collections::BTreeMap<String, serde_json::Value> = [
                ("seats.tmux_exe", serde_json::json!(tmux.to_string_lossy())),
                ("seats.host_timeout_s", serde_json::json!(15)),
            ].into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            struct Of(std::collections::BTreeMap<String, serde_json::Value>);
            impl Settings for Of {
                fn get(&self, key: &str) -> Result<serde_json::Value, String> { self.0.get(key).cloned().ok_or_else(|| format!("{key} is not set")) }
            }
            let host = tmux::Tmux::new(&Of(keys), None).unwrap().with_scope_runner(&runner);
            let start = Start { cwd: dir.to_string_lossy().into_owned(), place: None, title: "a".into(), line: "true".into(), folder: None, seat: "a".into(), had: None };
            host.start(&start).unwrap();
            host.stop("seat-a").unwrap();
            let calls = |name: &str| std::fs::read_to_string(dir.join(format!("{name}.calls"))).unwrap_or_default();
            let (scopes, sessions) = (calls("systemd-run"), calls("tmux"));
            let of = |word: &str| scopes.lines().filter(|l| l.contains(word)).count();
            assert_eq!((of("new-session"), of("kill-session")), (usize::from(works), 0), "{scopes}");
            assert!(scopes.lines().all(|l| l.starts_with("--user --scope ") && l.contains(" --expand-environment=no --unit=fleet-tmux-")), "{scopes}");
            assert_eq!(sessions.lines().filter(|l| l.starts_with("new-session -d -s seat-a ")).count(), 1, "started once either way: {sessions}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // danger: reached-people: a start said "started" of an agent whose window had already closed (0.1.6, a stranger's walk).
    #[test]
    fn a_window_that_closes_at_once_is_not_a_start() {
        let dir = std::env::temp_dir().join(format!("tmux-closed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmux = dir.join("tmux");
        let body = "#!/bin/sh\ncase \"$1\" in display-message) echo 1;; capture-pane) printf 'sh: cd: null directory\\nPane is dead (status 1)\\n';; esac\n";
        fleetd_infra::fs::replace_unsynced(&tmux, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
        let tmux = tmux.to_string_lossy().into_owned();
        let host = tmux::Tmux::new(&Closed(tmux), None).unwrap();
        let start = Start { cwd: dir.to_string_lossy().into_owned(), place: None, title: "a".into(), line: "true".into(), folder: None, seat: "a".into(), had: None };
        let why = host.start(&start).unwrap_err().to_string();
        assert!(why.contains("its window closed") && why.ends_with("sh: cd: null directory"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: the remover of lane folders asks this list, and a pane it does not see lets a folder in use be deleted.
    #[test]
    fn tmux_names_every_pane_and_its_folder_to_the_remover_of_rooms_or_refuses() {
        let dir = std::env::temp_dir().join(format!("tmux-rooms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let census = |says: &str| {
            let tmux = dir.join("tmux");
            fleetd_infra::fs::replace_unsynced(&tmux, format!("#!/bin/sh\n{says}\n").as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
            let host: Box<dyn PaneHost> = Box::new(tmux::Tmux::new(&Closed(tmux.to_string_lossy().into_owned()), None).unwrap());
            PaneCensus::read(Some(("tmux".into(), host)), "tmux")
        };
        let two = census("printf '0:seat-a:%%1:/r/wt/x\\n0:mine:%%7:/r/wt/y/a:b\\n1:seat-b:%%9:\\n'").unwrap();
        assert_eq!((two.at(std::path::Path::new("/r/wt/x")), two.at(std::path::Path::new("/r/wt/y"))), (vec!["seat-a %1".to_owned()], vec!["mine %7".to_owned()]));
        assert!(two.at(std::path::Path::new("/r/wt/z")).is_empty());
        for (says, why) in [("printf '0:seat-a:%%1:\\n'", "names no folder"), ("printf 'what\\n'", "names no folder"), ("echo 'lost server' >&2; exit 1", "lost server")] {
            assert!(census(says).unwrap_err().contains(why), "{says}");
        }
        assert!(census("echo 'no server running on /tmp/tmux-0/default' >&2; exit 1").unwrap().at(std::path::Path::new("/")).is_empty(), "no server, no pane");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Closed(String);
    impl Settings for Closed {
        fn get(&self, key: &str) -> Result<serde_json::Value, String> {
            Ok(match key {
                "seats.tmux_exe" => serde_json::json!(self.0),
                "seats.host_timeout_s" => serde_json::json!(15),
                _ => return Err(format!("{key} is not set")),
            })
        }
    }

    #[test]
    fn headless_start_launches_in_transient_service_and_falls_back_on_runner_error() {
        assert_eq!(headless::headless_slice("fleet-demopc"), "agents-fleet_demopc.slice");
        assert_eq!(headless::headless_slice("Seat.1"), "agents-seat_1.slice");
        assert_eq!(headless::headless_slice(""), "agents.slice");
        assert_eq!(headless::headless_slice("---"), "agents.slice");
        assert!(headless::running_in_resident_service(
            "0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-fleetd-current.service\n"
        ));
        assert!(!headless::running_in_resident_service(
            "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-fleet_demopc.slice/fleet-headless-pane_1.service\n"
        ));
        assert!(!headless::running_in_resident_service(
            "0::/user.slice/user-1000.slice/user@1000.service/fleet-checks.slice/fleet-check-1.service\n"
        ));
        assert!(!headless::running_in_resident_service(
            "0::/user.slice/user-1000.slice/user@1000.service/fab.slice/fab-job-1.scope\n"
        ));

        for works in [true, false] {
            let dir = std::env::temp_dir().join(format!("headless-unit-{works}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let pid_file = dir.join("child.pid");
            let sr_calls = dir.join("systemd-run.calls");
            let sc_calls = dir.join("systemctl.calls");
            let script = |name: &str, body: &str| {
                let path = dir.join(name);
                fleetd_infra::fs::replace_unsynced(
                    &path,
                    format!("#!/bin/sh\n{body}").as_bytes(),
                    fleetd_infra::fs::ReplaceOptions { mode: 0o755 },
                )
                .unwrap();
                path
            };
            let sr_body = if works {
                format!(
                    concat!(
                        "printf '%s\\n' \"$*\" >> '{}'\n",
                        "log=''\n",
                        "for a in \"$@\"; do\n",
                        "  case \"$a\" in StandardOutput=append:*) log=\"${{a#StandardOutput=append:}}\" ;; esac\n",
                        "done\n",
                        "while [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done\n",
                        "shift\n",
                        // The real one answers once the service leads its own session: so does this, whoever runs first.
                        "pid='{}'; rm -f \"$pid\"\n",
                        "setsid sh -c 'echo $$ > \"$0.new\" && mv \"$0.new\" \"$0\" && exec \"$@\"' \"$pid\" \"$@\" </dev/null >>\"$log\" 2>&1 &\n",
                        "while [ ! -s \"$pid\" ]; do sleep 0.01; done\n",
                        "exit 0\n"
                    ),
                    sr_calls.display(),
                    pid_file.display()
                )
            } else {
                format!("printf '%s\\n' \"$*\" >> '{}'\necho 'no bus' >&2\nexit 1\n", sr_calls.display())
            };
            let sc_body = format!(
                concat!(
                    "printf '%s\\n' \"$*\" >> '{}'\n",
                    "if [ \"$2\" = show ]; then\n",
                    "  p=$(cat '{}' 2>/dev/null || echo 0)\n",
                    "  printf '%s\\n%s\\n' \"$p\" \"$p\"\n",
                    "elif [ \"$2\" = stop ]; then\n",
                    "  p=$(cat '{}' 2>/dev/null || echo 0)\n",
                    "  [ \"$p\" -gt 1 ] && kill -TERM -- \"-$p\" 2>/dev/null || true\n",
                    "fi\n",
                    "exit 0\n"
                ),
                sc_calls.display(),
                pid_file.display(),
                pid_file.display()
            );
            let sr = script("systemd-run", &sr_body);
            let sc = script("systemctl", &sc_body);
            let mut host = headless::Headless::new(&Keys(dir.clone()))
                .unwrap()
                .with_service_runner(&sr, &sc);

            let start = Start {
                cwd: dir.to_string_lossy().into_owned(),
                place: None,
                title: "fleet-demopc helper task/24093".into(),
                line: "echo isolated-ok; sleep 30".into(),
                folder: None,
                seat: "fleet-demopc".into(),
                had: None,
            };
            let handle = host.start(&start).unwrap();
            let calls = std::fs::read_to_string(&sr_calls).unwrap_or_default();
            assert_eq!(calls.lines().count(), 1, "systemd-run must be attempted once: {calls}");
            let line = calls.lines().next().unwrap();
            assert!(line.contains("--user --collect --quiet --expand-environment=no"), "{line}");
            assert!(line.contains("--slice=agents-fleet_demopc.slice"), "{line}");
            assert!(line.contains(&format!("--unit=fleet-headless-{handle}")), "{line}");
            assert!(line.contains("-p Type=exec"), "{line}");
            assert!(line.contains("-p StandardInput=null"), "{line}");
            assert!(line.contains("-p KillMode=control-group"), "{line}");
            assert!(line.contains("-p OOMPolicy=continue"), "{line}");
            let panes = dir.join("hl").join("panes");
            assert!(line.contains(&format!("StandardOutput=append:{}", panes.join(format!("{handle}.log")).display())), "{line}");
            let rec: serde_json::Value = serde_json::from_slice(
                &std::fs::read(panes.join(format!("{handle}.json"))).unwrap(),
            )
            .unwrap();
            let pid = rec["pid"].as_i64().unwrap();
            assert!(pid > 1 && rec["start"].as_i64().is_some(), "live pid & start recorded: {rec}");
            if works {
                let expected_pid: i64 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
                assert_eq!(pid, expected_pid, "record must carry transient service MainPID");
            }
            host.stop(&handle).unwrap();

            if works {
                // Empty seat falls back to agents.slice.
                let empty_start = Start { seat: String::new(), line: "sleep 30".into(), ..start.clone() };
                let h2 = host.start(&empty_start).unwrap();
                let calls2 = std::fs::read_to_string(&sr_calls).unwrap();
                assert!(calls2.lines().nth(1).unwrap().contains("--slice=agents.slice"), "{calls2}");
                host.stop(&h2).unwrap();

                // Unreadable /proc after transient start must stop the transient unit and return Err unrecorded.
                // A regular file as proc root yields ENOTDIR (not ENOENT), which RealStat surfaces as Unread.
                let bad_proc = dir.join("not-a-proc-dir");
                std::fs::write(&bad_proc, b"x").unwrap();
                host.proc = bad_proc;
                let err = host.start(&start);
                assert!(err.is_err(), "unreadable /proc must refuse start");
                let sc_log = std::fs::read_to_string(&sc_calls).unwrap_or_default();
                assert!(sc_log.lines().any(|l| l.contains("stop fleet-headless-pane_")), "must stop unrecorded unit: {sc_log}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn every_send_through_a_built_host_writes_its_typed_row() {
        let dir = std::env::temp_dir().join(format!("typing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = host_of(&Keys(dir.clone()), "headless").unwrap();
        let _ = host.send("term_1", "go  on\nnow", true);
        let _ = host.send("term_1", "  ", true);
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(fleetd_infra::panetyped::path(&dir))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "a blank send is no row: {rows:?}");
        assert_eq!(rows[0]["digest"], serde_json::json!(fleetd_infra::panetyped::digest("go on now")));
        assert_eq!((rows[0]["to"].as_str(), rows[0]["via"].as_str()), (Some("term_1"), Some("headless/send")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Gate-2 memory: `panetyped.jsonl` grew without bound; every send appends and nothing trimmed. The record keeps
    /// its newest whole lines under its 4 MiB byte cap, never fewer than its keep-lines floor.
    #[test]
    fn the_typed_record_trims_past_its_byte_cap() {
        struct Capped(std::path::PathBuf);
        impl Settings for Capped {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    "seats.headless_state_root" => Ok(serde_json::json!(self.0.join("hl").to_string_lossy())),
                    _ => Err(format!("{key} is not set")),
                }
            }
            fn typed_record(&self) -> Option<std::path::PathBuf> {
                Some(self.0.clone())
            }
        }
        let dir = std::env::temp_dir().join(format!("typing-trim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // ~3100 B rows; 1500 seeds ≈ 4.6 MiB, over the 4 MiB cap (floor 512 lines ≈ 1.6 MiB never binds).
        let path = fleetd_infra::panetyped::path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pad = "x".repeat(3000);
        let mut seeded = String::new();
        for i in 0..1500 {
            let row = serde_json::json!({"at": 1.0, "chars": 1, "digest": format!("d{i}"), "to": null, "via": format!("seed/{pad}")});
            seeded.push_str(&row.to_string());
            seeded.push('\n');
        }
        std::fs::write(&path, seeded).unwrap();
        let host = host_of(&Capped(dir.clone()), "headless").unwrap();
        for i in 0..4 {
            let _ = host.send("term_1", &format!("trim probe {i}"), false);
        }
        let kept: Vec<String> = std::fs::read_to_string(&path).unwrap().lines().map(str::to_owned).collect();
        let bytes: usize = kept.iter().map(|l| l.len() + 1).sum();
        assert!(
            bytes <= fleetd_infra::panetyped::DEFAULT_MAX_BYTES as usize || kept.len() <= 512,
            "panetyped.jsonl holds {bytes} B in {} lines past its 4 MiB cap (floor 512 lines)",
            kept.len()
        );
        assert!(kept.iter().all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()), "a trim cut a line");
        assert!(kept.last().unwrap().contains(&fleetd_infra::panetyped::digest("trim probe 3")), "the newest send must survive: {:?}", kept.last());
        assert!(kept.iter().any(|l| l.contains("seed/")), "recent seeds must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct Pane2 {
        swallow: usize,
        boxless: bool,
        /// The host draws the box bare whatever it holds and names its text as the draft (Orca), under a named session's rule.
        composer: bool,
        /// The host's own receipt of the line, when it gives one (Orca's `--wait-submit`).
        receipt: Option<bool>,
        tails: std::sync::atomic::AtomicUsize,
        held: std::sync::Mutex<String>,
        keys: std::sync::Mutex<Vec<(String, bool)>>,
    }

    struct Shared(std::sync::Arc<Pane2>);

    impl PaneHost for Shared {
        fn name(&self) -> &str { "fake" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
            self.0.tails.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.0.boxless {
                return Ok("$ cargo build\n   Compiling fleetd".into());
            }
            let rule = "\u{2500}".repeat(60);
            if self.0.composer {
                return Ok(format!("\u{25cf} done\n{rule} seat-a \u{2500}\n\u{276f}\n{rule}\n  opus | ~/dev"));
            }
            let held = self.0.held.lock().unwrap().clone();
            // The box wraps a long line at 60 columns, continuation rows indented as Claude Code draws them.
            let chars: Vec<char> = held.chars().collect();
            let mut boxed: Vec<String> = chars.chunks(58).map(|c| c.iter().collect()).collect();
            if boxed.is_empty() {
                boxed.push(String::new());
            }
            let body = boxed.iter().enumerate().map(|(i, r)| if i == 0 { format!("\u{276f} {r}") } else { format!("  {r}") }).collect::<Vec<_>>().join("\n");
            Ok(format!("\u{273b} Cogitating\u{2026} (12s \u{00b7} esc to interrupt)\n{rule}\n{body}\n{rule}\n  opus | ~/dev\n  \u{23f5}\u{23f5} bypass permissions on"))
        }
        fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let mut keys = self.0.keys.lock().unwrap();
            keys.push((text.to_owned(), enter));
            let mut held = self.0.held.lock().unwrap();
            held.push_str(text);
            let enters = keys.iter().filter(|(_, e)| *e).count();
            if enter && enters > self.0.swallow {
                held.clear();
            }
            Ok(())
        }
        fn send_submit(&self, handle: &str, text: &str) -> Result<Option<bool>, HostError> {
            self.send(handle, text, true)?;
            Ok(self.0.receipt)
        }
        fn reads_composer(&self) -> bool { self.0.composer }
        fn draft(&self, _: &str) -> Option<Draft> {
            let held = self.0.held.lock().unwrap().clone();
            self.0.composer.then_some(Ok(if held.is_empty() { (held, DraftState::Missing) } else { (held, DraftState::String) }))
        }
    }

    const REACH: &str = "[from beacons] [reach] row 3ab85e5ea64f in #seats from seat-events, 309s past chat.reach_s and not yet seen: @seat-a SEAT DEAF IN ITS TURN: seat-b has read Working with no live listener since 2026-12-12T17:26:07Z -- stay reachable with the fleet-side typed wake and `fleet chat wait --seat seat-a`";

    fn typing(pane: &std::sync::Arc<Pane2>, dir: &std::path::Path) -> Typing {
        Typing { inner: Box::new(Shared(pane.clone())), global: dir.to_path_buf(), submit: Submit { settle_s: 0.001, enters: 1 }, questions: Vec::new(), ledger: fleetd_infra::panetyped::Cap::default() }
    }

    fn rows(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(fleetd_infra::panetyped::path(dir)).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn a_reach_line_typed_into_a_busy_pane_whose_box_swallowed_its_enter_ends_up_submitted() {
        let dir = std::env::temp_dir().join(format!("typing-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = std::sync::Arc::new(Pane2 { swallow: 1, ..Pane2::default() });
        typing(&pane, &dir).send("term_1", REACH, true).unwrap();
        assert_eq!(pane.held.lock().unwrap().as_str(), "", "the reach line still sits in the pane's input box: the system never pressed Enter again");
        assert_eq!(*pane.keys.lock().unwrap(), vec![(REACH.to_owned(), true), (String::new(), true)], "one extra bare Enter, never the line twice");
        let rows = rows(&dir);
        assert_eq!(rows.len(), 2, "the send's row, then what its Enter came to: {rows:?}");
        assert_eq!(rows[0]["via"], serde_json::json!("fake/send"));
        assert_eq!((rows[1]["via"].as_str(), rows[1]["submitted"].as_bool(), rows[1]["enters"].as_i64()), (Some("fake/submit"), Some(true), Some(1)));
        assert_eq!(rows[1]["proof"], serde_json::json!("screen"), "no receipt: the screen decided it");
        assert_eq!(rows[1]["digest"], rows[0]["digest"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same stuck line where the host takes the box's text off the screen and names it as the draft, under a rule
    /// that carries the session's name: every fleet seat in Orca. The screen alone shows an empty box.
    #[test]
    fn a_line_stuck_in_a_box_only_the_hosts_draft_names_gets_its_enter_too() {
        let dir = std::env::temp_dir().join(format!("typing-draftbox-{}", std::process::id()));
        for (swallow, submitted, enters) in [(0, true, 0), (1, true, 1), (9, false, 1)] {
            let _ = std::fs::remove_dir_all(&dir);
            let pane = std::sync::Arc::new(Pane2 { swallow, composer: true, ..Pane2::default() });
            typing(&pane, &dir).send("term_1", REACH, true).unwrap();
            let rows = rows(&dir);
            assert_eq!((rows[1]["submitted"].as_bool(), rows[1]["enters"].as_i64()), (Some(submitted), Some(enters)), "{swallow} swallowed: {rows:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_hosts_receipt_of_a_turn_start_is_the_proof_and_the_screen_is_not_read() {
        let dir = std::env::temp_dir().join(format!("typing-receipt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = std::sync::Arc::new(Pane2 { receipt: Some(true), ..Pane2::default() });
        typing(&pane, &dir).send("term_1", REACH, true).unwrap();
        assert_eq!(pane.tails.load(std::sync::atomic::Ordering::Relaxed), 0, "a receipt of a turn start needs no screen read");
        assert_eq!(pane.keys.lock().unwrap().len(), 1, "and no extra Enter");
        let rows = rows(&dir);
        assert_eq!((rows[1]["submitted"].as_bool(), rows[1]["proof"].as_str(), rows[1]["enters"].as_i64()), (Some(true), Some("receipt"), Some(0)), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_receipt_that_names_no_turn_start_falls_back_to_the_screen_and_its_one_enter() {
        let dir = std::env::temp_dir().join(format!("typing-noreceipt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = std::sync::Arc::new(Pane2 { receipt: Some(false), swallow: 1, ..Pane2::default() });
        typing(&pane, &dir).send("term_1", REACH, true).unwrap();
        assert_eq!(pane.held.lock().unwrap().as_str(), "", "the screen fallback still submits the line");
        let rows = rows(&dir);
        assert_eq!((rows[1]["submitted"].as_bool(), rows[1]["proof"].as_str(), rows[1]["enters"].as_i64()), (Some(true), Some("screen"), Some(1)), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_line_still_held_after_its_extra_enters_is_recorded_unsubmitted_and_typed_no_further() {
        let dir = std::env::temp_dir().join(format!("typing-stuck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = std::sync::Arc::new(Pane2 { swallow: 9, ..Pane2::default() });
        typing(&pane, &dir).send("term_1", REACH, true).unwrap();
        assert_eq!(pane.keys.lock().unwrap().len(), 2, "seats.submit_enters bounds the extra Enters at 1");
        let rows = rows(&dir);
        assert_eq!((rows[1]["submitted"].as_bool(), rows[1]["enters"].as_i64()), (Some(false), Some(1)), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_screen_with_no_input_box_gets_no_extra_enter_and_a_null_verdict() {
        let dir = std::env::temp_dir().join(format!("typing-boxless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = std::sync::Arc::new(Pane2 { swallow: 9, boxless: true, ..Pane2::default() });
        typing(&pane, &dir).send("term_1", REACH, true).unwrap();
        assert_eq!(pane.keys.lock().unwrap().len(), 1, "an Enter into a screen not proved to show the line could answer a dialog");
        assert_eq!(rows(&dir)[1]["submitted"], serde_json::Value::Null);
        // A key sent without Enter (the box's own keystrokes) confirms nothing.
        typing(&pane, &dir).send("term_1", "x", false).unwrap();
        assert_eq!(rows(&dir).len(), 3, "a keystroke is a send row and no verdict row");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_box_reads_its_own_line_through_wrapping_and_never_another() {
        let rule = "\u{2500}".repeat(40);
        let screen = |body: &str| format!("out\n{rule}\n{body}\n{rule}\n  footer");
        assert_eq!(holds_line(&screen("\u{276f}"), REACH), Some(false), "an empty box");
        assert_eq!(holds_line(&format!("out\n{rule} seat-a \u{2500}\n\u{276f}\n{rule}\n  footer"), REACH), Some(false), "the box of a named session");
        assert_eq!(holds_line(&screen("\u{276f} [from beacons] [reach] row 3ab85e\n  5ea64f in #seats from"), REACH), Some(true), "a wrapped head");
        assert_eq!(holds_line(&screen("\u{276f} what does the owner think of this"), REACH), Some(false), "a person's text");
        for word in ["in", "[from", "a"] {
            assert!(REACH.contains(word));
            assert_eq!(holds_line(&screen(&format!("\u{276f} {word}")), REACH), Some(false), "a person's first letters, also found in the line");
        }
        assert_eq!(holds_line(&screen("\u{276f} go on"), "go on"), Some(true), "a short line whole");
        assert_eq!(holds_line(&screen("\u{276f} [Pasted text #2 +14 lines]"), REACH), Some(true), "the harness's paste placeholder");
        assert_eq!(holds_line("\u{276f} no rule above", REACH), None, "no framed box");
        let pi = |body: &str| format!("pi output\n{rule}\n{body}\n{rule}\n~/work/demo (lane)\n\u{2191}59M \u{2193}327k 72.6%/216k (auto)  qwen3");
        assert_eq!(holds_line(&pi("[from beacons] [reach] row 3ab85e5ea64f in\n#seats from seat-events"), REACH), Some(true), "a pi box holding the line");
        assert_eq!(holds_line(&format!("pi output\n{rule}\n{rule}\n~/dev\n\u{2191}59M \u{2193}327k 72.6%/216k (auto)  qwen3"), REACH), Some(false), "an empty pi box");
        assert_eq!(holds_line(&pi("his own words"), REACH), Some(false), "a pi box holding a person's words");
        // OpenCode 2.5.1 draws a long paste as one mark: an Enter that was lost there is seen, a person's own paste is not
        // ours.
        let opencode = |body: &str| format!("  \u{2503}\n  \u{2503}  {body}\n  \u{2503}\n  \u{2503}  Build auto \u{b7} qwenlocal Local\n  \u{2579}{}\n  ~/box:main    17.7K (3%)  ctrl+p commands\n", "\u{2580}".repeat(80));
        assert_eq!(holds_line(&opencode("[Pasted ~1 lines]"), REACH), Some(true), "OpenCode's mark for the pasted line");
        assert_eq!(holds_line(&opencode("[Pasted ~7 lines]"), REACH), Some(false), "a person's paste of seven lines");
    }

    /// A pane at `screen` that records every key, its input box read as `drafts` in turn (the last one stands).
    struct Page {
        screen: Result<String, HostError>,
        drafts: std::sync::Mutex<Vec<&'static str>>,
        keys: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl PaneHost for Page {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { self.screen.clone() }
        fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
            self.keys.lock().unwrap().push(format!("{text:?} enter={enter}"));
            Ok(())
        }
        fn conditional_send(&self) -> bool { true }
        fn send_fold_input(&self, _: &str, _: i64, _: &str, text: &str, enter: bool) -> Result<bool, HostError> {
            self.send("", text, enter).map(|()| true)
        }
        fn draft(&self, _: &str) -> Option<Draft> {
            let mut drafts = self.drafts.lock().unwrap();
            let text = if drafts.len() > 1 { drafts.remove(0) } else { drafts[0] };
            Some(Ok((text.to_owned(), DraftState::String)))
        }
    }

    /// The catalog's own settings, with the typed record under a scratch dir and no settle waits.
    struct Shipped(std::path::PathBuf);
    impl Settings for Shipped {
        fn get(&self, key: &str) -> Result<serde_json::Value, String> {
            crate::duty::shipped_defaults().get(key).cloned().ok_or_else(|| format!("{key} is not set"))
        }
        fn typed_record(&self) -> Option<std::path::PathBuf> { Some(self.0.clone()) }
        fn submit_settle_s(&self) -> f64 { 0.0 }
    }

    /// THE GUARD: the account switch left four Claude seats at "This session belongs to another account", and fleet
    /// typed its lines into them: each Enter took the option under the cursor ("Exit Claude Code" first). A send into a
    /// pane at its CLI's own question writes zero bytes, through every door: the gated line, the raw send, one key, and
    /// the conditional send.
    #[test]
    fn a_send_into_a_pane_at_its_clis_question_writes_zero_bytes() {
        use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_ACCOUNT_COPY, CLAUDE_TRUST, CLAUDE_TRUST_NARROW};
        let dir = std::env::temp_dir().join(format!("typing-asking-{}", std::process::id()));
        for (page, question) in [(CLAUDE_ACCOUNT, "This session belongs to another account"), (CLAUDE_ACCOUNT_COPY, "Go Back"),
            (CLAUDE_TRUST, "Quick safety check"), (CLAUDE_TRUST_NARROW, "Quick safety check"), (crate::cliprompt::GROK_PERMISSION, "Yes, proceed")] {
            for drafts in [vec![""], vec!["", "h", "he"]] {
                let _ = std::fs::remove_dir_all(&dir);
                let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let pane = Page { screen: Ok(page.to_owned()), drafts: std::sync::Mutex::new(drafts.clone()), keys: keys.clone() };
                let host = Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone()));
                let gated = Gated::new(&host, None, 1.0).with_harness(Some("claude-native"));
                let clock = std::cell::Cell::new(0.0);
                let mut sleep = |s: f64| clock.set(clock.get() + s);
                let mut now = || clock.get();
                let mut clock = BoxClock { sleep: &mut sleep, now: &mut now };
                let line = gated.type_into_bounded("seat-x", "p", REACH, &mut clock, None);
                let (send, key, fold) = (host.send("p", REACH, true), keys::type_key(&host, "p", b"\x1b"), host.send_fold_input("p", 1, "", REACH, true));
                assert_eq!(*keys.lock().unwrap(), Vec::<String>::new(), "{question}: a send went into the question ({drafts:?})");
                let owed = match &line { Typed::Held { why, .. } => why.contains(question), Typed::Present(_) => drafts.len() > 1, _ => false };
                assert!(owed, "the line stays owed, the question named or a person typing at it: {line:?}");
                for said in [send.map(|()| true), key.map(|()| true), fold] {
                    assert!(said.as_ref().is_err_and(|e| e.to_string().contains(question)), "{question}: {said:?}");
                }
                assert!(!fleetd_infra::panetyped::path(&dir).exists(), "a line that was not typed is not recorded as typed");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two screens a live Claude Code seat drew: its box at work, and one in a pane too short to draw the box's foot.
    fn busy_and_short() -> [String; 2] {
        let rule = "\u{2500}".repeat(40);
        let work = format!("\u{25cf} Running 1 shell command\u{2026}\n\u{273b} Combobulating\u{2026} (1m 16s)\n{rule} seat-x \u{2500}\n\u{276f}\u{a0}\n");
        [format!("{work}{rule}\n  opus | ~/dev\n  \u{23f5}\u{23f5} bypass permissions on\n"), work]
    }

    // danger: login: the Enter of fleet's own line takes the option under the cursor of a sign-in or permission page that nobody chose.
    #[test]
    fn at_an_unknown_claude_page_fleets_own_line_waits_and_an_asked_one_goes_in() {
        let rule = "\u{2500}".repeat(40);
        let menu = " \u{276f} 1. Yes, and stay signed in\n   2. No, exit\n\n Enter to confirm\n";
        let [busy, short] = busy_and_short();
        let named = "it begins \"Let this helper use\"";
        for (screen, why) in [
            (Ok(format!("{rule}\n Let this helper use seat-x@example.com?\n\n{menu}")), named),
            // The page over the rows of a box drawn before it.
            (Ok(format!("{busy}{rule}\n Let this helper use /home/x now?\n\n{menu}")), named),
            (Ok(menu.to_owned()), UNKNOWN_PAGE),
            // The box's own sign marks a list's row: in a short pane, over a rule, and bare of numbers over the menu's foot.
            (Ok(format!("{rule}\n\u{276f} 1. Yes, and stay signed in\n")), UNKNOWN_PAGE),
            (Ok(format!("{rule}\n\u{276f} 1. Yes, and stay signed in\n  2. No\n{rule}\n")), UNKNOWN_PAGE),
            (Ok(format!("{rule}\n\u{276f} Yes, go on\n  No\n{rule}\n Enter to confirm \u{b7} Esc to cancel\n")), UNKNOWN_PAGE),
            (Ok(format!("{rule}\n\u{276f} Yes, go on\n  No\n")), UNKNOWN_PAGE),
            (Ok("  \n".to_owned()), "reads blank"),
            (Err(HostError::unreadable("gone")), "could not be read"),
            (Ok(busy), ""), (Ok(short), ""),
        ] {
            let dir = std::env::temp_dir().join(format!("typing-page-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for draft in ["", "a grey suggestion"].into_iter().take(if why.is_empty() { 1 } else { 2 }) {
                let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let pane = Page { screen: screen.clone(), drafts: std::sync::Mutex::new(vec![draft]), keys: keys.clone() };
                let host = Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone()));
                let gated = |automatic| Gated::new(&host, None, 1.0).with_harness(Some("claude-native")).automatic(automatic);
                let typed = gated(true).type_into("seat-x", "p", REACH, &mut |_| {});
                let sent = keys.lock().unwrap().clone();
                if why.is_empty() {
                    assert!(typed == Typed::Sent && sent.last().is_some_and(|k| k.contains("enter=true")), "{screen:?}: {typed:?} {sent:?}");
                } else {
                    assert!(matches!(&typed, Typed::Held { why: said, .. } | Typed::Refused(said) if said.contains(why) && !said.contains("example") && !said.contains("/home")), "{screen:?}: {typed:?}");
                    assert_eq!(matches!(typed, Typed::Held { .. }), screen.is_ok(), "a page is waited for: {screen:?}");
                    assert_eq!(sent, Vec::<String>::new(), "{screen:?}");
                    // The same line somebody asked for goes in, whatever page stands there.
                    if screen.is_ok() && draft.is_empty() {
                        assert_eq!(gated(false).type_into("seat-x", "p", REACH, &mut |_| {}), Typed::Sent, "{screen:?}");
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A question already answered stays in the rows above its CLI's input box, and a quoted one is prose: both are typed into.
    #[test]
    fn a_question_above_the_input_box_holds_no_line() {
        use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_BOX, CLAUDE_TRUST};
        let dir = std::env::temp_dir().join(format!("typing-answered-{}", std::process::id()));
        for above in [CLAUDE_ACCOUNT, CLAUDE_TRUST, "the pane said \"This session belongs to another account\" twice\n"] {
            let screen: &'static str = Box::leak(format!("{above}{CLAUDE_BOX}").into_boxed_str());
            let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let pane = Page { screen: Ok(screen.to_string()), drafts: std::sync::Mutex::new(vec![""]), keys: keys.clone() };
            Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone())).send("p", "go on", true).unwrap();
            assert_eq!(*keys.lock().unwrap(), vec!["\"go on\" enter=true".to_owned()], "{above}");
        }
        // A helper's page takes letters as its own keys ("x" cancels the helper), so no line goes in there.
        for page in [crate::cliprompt::tests::HelperPane::finished(), crate::cliprompt::tests::HelperPane::running(), crate::cliprompt::tests::HelperPane::list()] {
            let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let pane = Page { screen: Ok(page), drafts: std::sync::Mutex::new(vec![""]), keys: keys.clone() };
            let refused = Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone())).send("p", "fix x", true);
            assert!(refused.is_err_and(|e| e.code() == Some(crate::cliprompt::ASKING)) && keys.lock().unwrap().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A line whose Enter opened the question (the message that finds the account moved): the box above the question still
    /// shows the line, and the one more Enter a swallowed line gets would pick the question's first option.
    #[test]
    fn a_line_that_opened_a_question_gets_no_second_enter() {
        use crate::cliprompt::tests::CLAUDE_ACCOUNT;
        struct Opens(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl PaneHost for Opens {
            fn name(&self) -> &str { "orca" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
            fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
            fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
                let rule = "\u{2500}".repeat(60);
                let typed = self.0.lock().unwrap().len();
                Ok(if typed == 0 { format!("{rule}\n\u{276f} \n{rule}\n") } else { format!("{rule}\n\u{276f} go on\n{rule}\n{CLAUDE_ACCOUNT}") })
            }
            fn send(&self, _: &str, text: &str, _: bool) -> Result<(), HostError> { self.0.lock().unwrap().push(text.to_owned()); Ok(()) }
        }
        let dir = std::env::temp_dir().join(format!("typing-opens-{}", std::process::id()));
        let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = Typing::over(Box::new(Opens(keys.clone())), dir.clone(), &Shipped(dir.clone()));
        host.submit = Submit { settle_s: 0.001, enters: 1 };
        host.send("p", "go on", true).unwrap();
        assert_eq!(*keys.lock().unwrap(), vec!["go on".to_owned()], "the extra Enter went into the question");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The deliberate answer still types at the question every other send is refused at, past the same gates, and lands on the
    /// option it names; a person typing in the pane stops it with no key pressed.
    #[test]
    fn an_answer_goes_into_the_question_no_line_may_enter() {
        use crate::cliprompt::{Prompt, tests::Menu};
        struct Asks { menu: std::sync::Arc<std::sync::Mutex<Menu>>, drafts: std::sync::Mutex<Vec<&'static str>> }
        impl PaneHost for Asks {
            fn name(&self) -> &str { "orca" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
            fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
            fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(self.menu.lock().unwrap().draw()) }
            fn send(&self, _: &str, text: &str, _: bool) -> Result<(), HostError> { self.menu.lock().unwrap().press(text); Ok(()) }
            fn draft(&self, _: &str) -> Option<Draft> {
                let mut drafts = self.drafts.lock().unwrap();
                let text = if drafts.len() > 1 { drafts.remove(0) } else { drafts[0] };
                Some(Ok((text.to_owned(), DraftState::String)))
            }
        }
        let dir = std::env::temp_dir().join(format!("typing-answers-{}", std::process::id()));
        let row = Prompt::parse("Do you trust the files in this folder? => option: Yes, proceed").unwrap();
        for (drafts, chose, keys) in [(vec![""], Some("Yes, proceed"), vec!["\x1b[B", "\r"]), (vec!["", "h", "he"], None, vec![])] {
            let menu = std::sync::Arc::new(std::sync::Mutex::new(Menu { text: row.text.clone(), options: vec!["No, exit", "Yes, proceed"], ..Menu::default() }));
            let host = Typing::over(Box::new(Asks { menu: menu.clone(), drafts: std::sync::Mutex::new(drafts) }), dir.clone(), &Shipped(dir.clone()));
            let gated = Gated::new(&host, None, 1.0).with_harness(Some("vendor-cli"));
            assert!(host.send("p", "go on", true).is_err_and(|e| e.code() == Some(crate::cliprompt::ASKING)));
            let typed = gated.answer_into("seat-x", "p", &row, 1.0, &mut |_| {});
            let menu = menu.lock().unwrap();
            assert_eq!((menu.chose, menu.keys.clone()), (chose, keys.into_iter().map(str::to_owned).collect::<Vec<_>>()), "{typed:?}");
            assert_eq!(typed == Typed::Sent, chose.is_some(), "{typed:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH: `Gated::answer_into` answers a vendor-CLI modal dialog (where no empty composer sits on screen — Orca
    /// reads `DraftState::Missing`/`Null`, tmux reads the menu row under the cursor) without appending Enter, while
    /// still gating on holds, owner presence, active typing during settle, unreadable draft slots, and a non-empty
    /// Orca composer.
    #[test]
    fn keys_into_answers_vendor_modal_dialogs_and_enforces_gates() {
        struct DialogHost {
            reads_composer: bool,
            drafts: std::sync::Mutex<std::collections::VecDeque<Option<Draft>>>,
            sent: std::sync::Mutex<Vec<(String, bool)>>,
        }
        impl DialogHost {
            fn new(reads_composer: bool, seq: Vec<Option<Draft>>) -> Self {
                Self {
                    reads_composer,
                    drafts: std::sync::Mutex::new(seq.into()),
                    sent: std::sync::Mutex::new(Vec::new()),
                }
            }
        }
        impl PaneHost for DialogHost {
            fn name(&self) -> &str { "fake-dialog" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
            fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
            fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
            fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
                self.sent.lock().unwrap().push((text.to_owned(), enter));
                Ok(())
            }
            fn draft(&self, _: &str) -> Option<Draft> {
                let mut q = self.drafts.lock().unwrap();
                if q.len() > 1 { q.pop_front().unwrap() } else { q.front().cloned().flatten() }
            }
            fn reads_composer(&self) -> bool { self.reads_composer }
        }
        struct HeldSeat;
        impl Holds for HeldSeat {
            fn hold_episode(&self, _: &str) -> Result<(Option<String>, Option<String>), HostError> {
                Ok((Some("rested".to_owned()), None))
            }
        }
        let mut noop = |_: f64| {};
        let one = crate::cliprompt::Prompt::parse("Run a command\u{2026} => 1").unwrap();

        // 1. Orca modal dialog: no composer box (DraftState::Missing) on vendor-cli -> sends raw keys, enter=false.
        let orca_modal = DialogHost::new(true, vec![Some(Ok((String::new(), DraftState::Missing)))]);
        let g = Gated::new(&orca_modal, None, 1.0).with_harness(Some("vendor-cli"));
        assert_eq!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Sent);
        assert_eq!(*orca_modal.sent.lock().unwrap(), vec![("1".to_owned(), false)]);

        // 2. Tmux modal dialog: cursor sits on a menu row, stationary across settle -> sends raw keys, enter=false.
        let tmux_modal = DialogHost::new(false, vec![Some(Ok(("\u{2503} 2 (\u{25cf}) Yes, proceed".to_owned(), DraftState::String)))]);
        let g = Gated::new(&tmux_modal, None, 1.0).with_harness(Some("vendor-cli"));
        assert_eq!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Sent);
        assert_eq!(*tmux_modal.sent.lock().unwrap(), vec![("1".to_owned(), false)]);

        // 3. Held seat -> Typed::Held, never sends.
        let held_host = DialogHost::new(true, vec![Some(Ok((String::new(), DraftState::Missing)))]);
        let held = HeldSeat;
        let g = Gated::new(&held_host, Some(&held), 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Held { .. }));
        assert!(held_host.sent.lock().unwrap().is_empty());

        // 4. Screen/cursor moving during settle -> Typed::Present, never sends.
        let moving_host = DialogHost::new(
            false,
            vec![
                Some(Ok(("\u{2503} 1 (\u{25cf}) Yes".to_owned(), DraftState::String))),
                Some(Ok(("\u{2503} 2 (\u{25cf}) Yes, proceed".to_owned(), DraftState::String))),
            ],
        );
        let g = Gated::new(&moving_host, None, 1.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Present(_)));
        assert!(moving_host.sent.lock().unwrap().is_empty());

        // 5. Orca pane with non-empty composer draft -> Typed::Refused, never sends.
        let draft_host = DialogHost::new(true, vec![Some(Ok(("half typed".to_owned(), DraftState::String)))]);
        let g = Gated::new(&draft_host, None, 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Refused(ref w) if w.contains("holds text")));
        assert!(draft_host.sent.lock().unwrap().is_empty());

        // 6. Unreadable draft slot (transport error) -> fails closed Typed::Refused, never sends.
        let err_host = DialogHost::new(true, vec![Some(Err(HostError::unreadable("pane gone")))]);
        let g = Gated::new(&err_host, None, 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Refused(ref w) if w.contains("pane gone")));
        assert!(err_host.sent.lock().unwrap().is_empty());
    }

    /// A Claude Code box: keys push, a backspace pops, an Enter submits what the box holds. Its text is read back as the
    /// draft (empty named as `Missing`, as Orca does).
    #[derive(Default)]
    struct BoxHost {
        text: std::sync::Mutex<String>,
        submitted: std::sync::Mutex<Vec<String>>,
    }

    impl PaneHost for BoxHost {
        fn name(&self) -> &str { "box" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn reads_composer(&self) -> bool { true }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
            // A turn that ended: no working row over the box, so `claude_turn_runs` is false and the send goes on.
            let rule = "\u{2500}".repeat(40);
            Ok(format!("\u{273b} Baked for 8s\n{rule}\n\u{276f} \n{rule}\n  opus | ~/dev\n"))
        }
        fn draft(&self, _: &str) -> Option<Draft> {
            let text = self.text.lock().unwrap().clone();
            let state = if text.is_empty() { DraftState::Missing } else { DraftState::String };
            Some(Ok((text, state)))
        }
        fn send(&self, _: &str, keys: &str, enter: bool) -> Result<(), HostError> {
            let mut text = self.text.lock().unwrap();
            for key in keys.chars() {
                match key {
                    '\u{7f}' => { text.pop(); }
                    '\u{15}' => text.clear(),
                    '\r' => {}
                    _ => text.push(key),
                }
            }
            if enter || keys == "\r" {
                self.submitted.lock().unwrap().push(std::mem::take(&mut *text));
            }
            Ok(())
        }
    }

    /// WHY NO LINE FOLLOWED: a fleetd reload ended the old front between its probe key and the backspace, so fleet's
    /// own `x` stood in the box and every later probe read it as a person's line. The typed record says whose key it
    /// is: a key the record shows fleet typed and never took back is taken back and the line goes. The same letter with
    /// no such record is a person's and stands.
    ///
    /// danger: refusal: without this a standing probe key reads as a person's line and the seat is never typed into again.
    #[test]
    fn a_probe_key_a_reload_left_in_the_box_is_taken_back_not_read_as_a_person() {
        let line = "[from beacons] read your row";
        for ours in [true, false] {
            let dir = std::env::temp_dir().join(format!("probe-left-{ours}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let box_ = std::sync::Arc::new(BoxHost::default());
            let host = Typing::over(Box::new(BoxShared(box_.clone())), dir.clone(), &Shipped(dir.clone()));
            if ours {
                // Fleet's own key in, its backspace lost to the reload: the record's last `send` of `x` with no `take_back`
                // after it is what says the standing key is fleet's.
                host.send("p", "x", false).unwrap();
            } else {
                // The same letter, typed by no send of fleet's: nothing in the record says it is fleet's.
                box_.text.lock().unwrap().push('x');
            }
            let (mut sleep, mut now) = (|_s: f64| {}, || 0.0);
            let said = probed_send(&host, "p", line, &mut BoxClock { sleep: &mut sleep, now: &mut now }, None);
            let (seen, submitted) = (box_.text.lock().unwrap().clone(), box_.submitted.lock().unwrap().clone());
            if ours {
                assert!(said.is_ok(), "fleet's own standing key must not read as a person's line: {said:?}");
                assert_eq!(submitted, vec![line], "the line goes once the key is cleared");
            } else {
                assert!(said.as_ref().is_err_and(|why| why.contains(PERSONS_LINE)), "a person's letter stands: {said:?}");
                assert_eq!((seen.as_str(), submitted.len()), ("x", 0), "the person's letter is left whole");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A pane one of fleet's lines is going into: the box holds the line from its keys till its Enter, and the Enter waits
    /// till the other typer has read the box once, or half a second when it reads nothing meanwhile.
    struct MidLine {
        text: std::sync::Mutex<String>,
        typing: std::sync::mpsc::Sender<()>,
        looked: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        entered: std::sync::mpsc::Sender<()>,
    }

    impl PaneHost for MidLine {
        fn name(&self) -> &str { "tmux" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((self.text.lock().unwrap().clone(), DraftState::String))) }
        fn send(&self, _: &str, keys: &str, _: bool) -> Result<(), HostError> {
            if keys == "/exit" { return Ok(()); }
            *self.text.lock().unwrap() = keys.to_owned();
            self.typing.send(()).unwrap();
            let _ = self.looked.lock().unwrap().recv_timeout(std::time::Duration::from_millis(500));
            self.text.lock().unwrap().clear();
            self.entered.send(()).unwrap();
            Ok(())
        }
    }

    /// danger: refusal: a press of the owner is thrown away and nothing is queued.
    #[test]
    fn a_line_fleet_is_still_typing_is_not_read_as_a_person_at_the_pane() {
        let (typing, began) = std::sync::mpsc::channel();
        let (look, looked) = std::sync::mpsc::channel();
        let (entered, done) = std::sync::mpsc::channel();
        let host = MidLine { text: Default::default(), typing, looked: std::sync::Mutex::new(looked), entered };
        std::thread::scope(|scope| {
            scope.spawn(|| Gated::new(&host, None, 0.0).with_harness(Some("claude-native")).type_into("a", "mid-line", "a wake", &mut |_| {}));
            began.recv().unwrap();
            let press = Gated::new(&host, None, 1.0).with_harness(Some("claude-native")).type_into("a", "mid-line", "/exit", &mut |_| {
                let _ = look.send(());
                let _ = done.recv_timeout(std::time::Duration::from_secs(5));
            });
            assert_eq!(press, Typed::Sent, "fleet's own wake read as a person");
        });
    }

    struct BoxShared(std::sync::Arc<BoxHost>);
    impl PaneHost for BoxShared {
        fn name(&self) -> &str { "box" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn reads_composer(&self) -> bool { true }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { self.0.tail("", 0) }
        fn draft(&self, _: &str) -> Option<Draft> { self.0.draft("") }
        fn send(&self, _: &str, keys: &str, enter: bool) -> Result<(), HostError> { self.0.send("", keys, enter) }
        fn take_back(&self, handle: &str, keys: &str) -> Result<(), HostError> { self.0.take_back(handle, keys) }
    }

    #[cfg(target_os = "linux")]
    fn headless_test_setup(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, i64, i64) {
        use crate::lifecycle::{RealStat, StatRead, StatSource};
        let root = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("fleetd-front");
        let panes = state.join("panes");
        std::fs::create_dir_all(&panes).unwrap();
        let self_pid = i64::from(std::process::id());
        let StatRead::Read(birth) = RealStat::at(std::path::Path::new("/proc")).stat(self_pid) else {
            panic!("could not stat self pid");
        };
        let self_start = i64::try_from(birth.starttime).unwrap();
        (root, state, panes, self_pid, self_start)
    }

    #[cfg(target_os = "linux")]
    fn write_test_headless_pane(panes: &std::path::Path, handle: &str, pid: i64, start: i64, title: &str) {
        let log = panes.join(format!("{handle}.log"));
        std::fs::write(&log, b"").unwrap();
        let rec = serde_json::json!({"handle": handle, "title": title, "cwd": "/tmp/room", "pid": pid, "start": start, "log": log.to_string_lossy()});
        std::fs::write(panes.join(format!("{handle}.json")), rec.to_string()).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn open_test_headless_host(state: &std::path::Path) -> headless::Headless {
        headless::Headless::new_with_env(&Shipped(state.to_path_buf()), |k| {
            (k == "FLEETD_STATE_ROOT").then(|| state.to_string_lossy().into_owned())
        })
        .unwrap()
    }

    /// historical pane record on every call (~473 files x 40 calls/tick in lane-fill-nudge); settled pane
    /// records must serve from a stamp-keyed cache and single-handle liveness checks must not scan the dir.
    #[cfg(target_os = "linux")]
    #[test]
    fn headless_list_caches_settled_pane_records_and_helper_alive_avoids_dir_scan() {
        let (root, state, panes, self_pid, self_start) = headless_test_setup("headless-cache");
        let pad = "x".repeat(320);
        for i in 0..200usize {
            write_test_headless_pane(&panes, &format!("pane_dead_{i:04}"), 999_999_000 + i as i64, 12345, &format!("fleet-demoxc-qwen-2 helper task/{} {pad}", 10000 + i));
        }
        write_test_headless_pane(&panes, "pane_live_0", self_pid, self_start, "fleet-demoxc-qwen-2 helper task/20000");
        write_test_headless_pane(&panes, "pane_live_1", self_pid, self_start, "fleet-demoxc-qwen-2 helper task/20001");

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let host = open_test_headless_host(&state);
        assert_eq!(host.list(None).unwrap().iter().filter(|p| p.alive).count(), 2);

        let d0 = headless::PANE_JSON_DECODES.with(|c| c.get());
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert_eq!(host.list(None).unwrap().len(), 202);
        }
        let list_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        let list_decodes = headless::PANE_JSON_DECODES.with(|c| c.get()).saturating_sub(d0);
        assert!(list_rchar < 256 * 1024, "20 warm Headless::list() read {list_rchar} B (expected < 256 KiB)");
        assert_eq!(list_decodes, 0, "20 warm Headless::list() over settled panes must perform 0 JSON decodes (got {list_decodes})");

        let duty = crate::duty::SeatsDuty::new(&root, &state, None);
        let d1 = headless::PANE_JSON_DECODES.with(|c| c.get());
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert!(crate::duty::headless_helper_alive(&duty, "pane_live_0"));
            assert!(!crate::duty::headless_helper_alive(&duty, "pane_dead_0005"));
            assert!(!crate::duty::headless_helper_alive(&duty, "pane_missing"));
        }
        let alive_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r1);
        let alive_decodes = headless::PANE_JSON_DECODES.with(|c| c.get()).saturating_sub(d1);
        assert!(alive_rchar < 128 * 1024, "60 headless_helper_alive() read {alive_rchar} B (expected < 128 KiB)");
        assert_eq!(alive_decodes, 0, "60 warm headless_helper_alive() calls must perform 0 JSON decodes (got {alive_decodes})");

        drop(_settled);
        write_test_headless_pane(&panes, "pane_live_new", self_pid, self_start, "fleet-demoxc-qwen-2 helper task/20099");
        assert!(crate::duty::headless_helper_alive(&duty, "pane_live_new"));
        assert_eq!(host.list(None).unwrap().iter().filter(|p| p.alive).count(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: Headless::list re-reads /proc/<pid>/stat on every call for hundreds of historical dead
    /// panes whose PID was recycled by another process (burning rchar on width-note, plan-lead-tick, lane-fill-nudge).
    #[cfg(target_os = "linux")]
    #[test]
    fn headless_list_skips_proc_stat_re_reads_for_settled_proven_dead_panes() {
        let (root, state, panes, self_pid, self_start) = headless_test_setup("headless-dead-pid");
        let stale_start = self_start.saturating_sub(1000).max(1);
        assert_ne!(stale_start, self_start);
        // 60 settled panes whose PID is live (recycled) with a mismatched start time -> proven dead forever.
        for i in 0..60usize {
            write_test_headless_pane(&panes, &format!("pane_recycled_{i:04}"), self_pid, stale_start, &format!("fleet-demoxc-qwen-2 helper task/{}", 30000 + i));
        }
        write_test_headless_pane(&panes, "pane_live_only", self_pid, self_start, "fleet-demoxc-qwen-2 helper task/39999");

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let host = open_test_headless_host(&state);
        // Warm pass proves all 60 recycled-PID panes dead and populates cache.
        assert_eq!(host.list(None).unwrap().iter().filter(|p| p.alive).count(), 1);

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..50 {
            let listed = host.list(None).unwrap();
            assert_eq!(listed.len(), 61);
            assert_eq!(listed.iter().filter(|p| p.alive).count(), 1);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        // 50 calls x 1 live pane /proc/<pid>/stat (~300 B) is ~15 KiB; re-reading all 61 panes reads > 900 KiB.
        assert!(
            warm_rchar < 128 * 1024,
            "50 warm Headless::list() over 60 proven-dead recycled-PID panes read {warm_rchar} B (expected < 128 KiB)"
        );

        // Rewriting a dead pane record with live (pid, start) must invalidate proven_dead immediately.
        drop(_settled);
        write_test_headless_pane(&panes, "pane_recycled_0000", self_pid, self_start, "fleet-demoxc-qwen-2 helper task/30000");
        assert_eq!(host.list(None).unwrap().iter().filter(|p| p.alive).count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod box_is_only_tests {
    /// OpenCode 2.5.1 with a line typed into its box and no Enter, as `tmux capture-pane` drew it: under a talk, and on
    /// the page of a new one.
    #[test]
    fn an_opencode_box_that_holds_only_our_line_is_read_so() {
        let line = "You are box-qwen, an agent of the project box. Its room is #box: people and agents write to you there. Read it once now with fleet chat read --room box, answer there what begins with @box-qwen, and stop. Later, when a line here says that a room has a message for you, read it with the command it names.";
        for screen in ["\n     Build · qwen4-35b-a3b · 15.6s · 120.5 tok/s\n\n  ┃\n  ┃  You are box-qwen, an agent of the project box. Its room is #box: people and agents write to you there. Read it once now with fleet chat read --room box, answer there\n  ┃  what begins with @box-qwen, and stop. Later, when a line here says that a room has a message for you, read it with the command it names.\n  ┃\n  ┃  Build auto · qwen4-35b-a3b Local\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n  ~/box:main                                                                                                                                          5.9K (5%)  ctrl+p commands    ~/box:main", "▄\n                                                                                           █▀▀█ █▀▀█ █▀▀█ █▀▀▄ █▀▀▀ █▀▀█ █▀▀█ █▀▀█\n                                                                                           █  █ █  █ █▀▀▀ █  █ █    █  █ █  █ █▀▀▀\n                                                                                           ▀▀▀▀ █▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀\n\n                                                                                                  /update to install v2.7.0\n\n                                                                         ┃\n                                                                         ┃  You are box-qwen, an agent of the project box. Its room is #box:\n                                                                         ┃  people and agents write to you there. Read it once now with fleet chat\n                                                                         ┃  read --room box, answer there what begins with @box-qwen, and stop.\n                                                                         ┃  Later, when a line here says that a room has a message for you, read\n                                                                         ┃  it with the command it names.\n                                                                         ┃\n                                                                         ┃  Build · qwen4-35b-a3b Local\n                                                                         ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n                                                                         ~/box:main                                shift+tab agents  ctrl+p commands\n\n                                                                                                                                                                                                                     2.5.1"] {
            assert!(super::box_is_only(screen, line), "our line stands there and was not read: {screen}");
            assert!(!super::box_is_only(&screen.replace("it names.", "it names. and my own words"), line), "a person's words beside it: {screen}");
        }
    }

    #[test]
    fn a_line_in_the_talk_is_found_with_what_stands_under_it() {
        let line = "Back after a restart of your process. Arm no inbox beacon: fleet wakes you through your pane. Then read your room.";
        let talk = "  ┃\n  ┃  Back after a restart of your process. Arm no inbox beacon: fleet wakes            Context\n  ┃  you through your pane. Then read your room.\n  ┃\n\n     ready\n\n  ┃\n  ┃  Build auto\n";
        assert!(super::under_line(talk, line).is_some_and(|under| under.contains("ready") && !under.contains("Then read")));
        assert_eq!(super::under_line("  ┃\n  ┃  your\n  ┃  Build auto · qwen4\n     read your mail\n", line), None, "a word or two is chance");
    }
}
