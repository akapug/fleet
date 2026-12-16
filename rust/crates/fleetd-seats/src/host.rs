//! `host` — B3 placement on pane hosts (MAP.md section 4, budget 1,800).
//!
//! Owns: the [`PaneHost`] trait and its orca/tmux/headless/herdr adapters, the pane folder order and
//! location, mounted/parked tabs, orphan reattach, the presence check and the hold gate before typing.
//!
//! Ported from gen3 (all at `fleetd/seats/hosts/`, read at origin/main f9c8d4cf97):
//! - the protocol, the adapter registry and the cached `Hosts` facade: `__init__.py:196-200`
//!   (`REQUIRED`/`OPTIONAL`), `:207-220` (`PaneHost`), `:223-236` (`slots`/`conforming`), `:239-250`
//!   (`DraftText`), `:916-1102` (`Hosts`, the one-list-in-flight cache, `forget`), `:515-561`
//!   (the module-level PROGRAMS/SENDS/TARGETS/TEXTS/SUBMITS/GRAMMAR slots), `:678-720` (`split`,
//!   `module`, `coordinator`);
//! - the presence rule and the hold gate: `fleetd/seats/presence.py:114-133` (`attended`) and
//!   `:136-222` (`boxed_send`), `fleetd/seats/holdtell.py:17-49` (`held`/`refuse`);
//! - the Orca adapter: `orca.py:442-526` (`list`), `:528-550` (`worktree_inventory`), `:552-666`
//!   (`place`, `seats.orca_place_order` rungs), `:720-881` (`parked`/`draft`/`send`/`replace`/
//!   `reattach`);
//! - the tmux adapter: `tmux.py:136-331` (`list`/`draft`/`send`/`replace`/`_inventory`);
//! - the headless adapter: `headless.py:27-117` (a record per pane, `send` refuses).
//!
//! THE ONE LINE THIS MODULE EXISTS FOR. Before any key is typed, [`gate_send`] decides, as gen3
//! `recut.type_into_empty` does. A non-Claude pane is typed into only when its box is PROVEN empty: an
//! unreadable box is UNKNOWN, never an empty one (`Err(Unread)` is not `Ok("")`), and refuses. A Claude
//! Code pane's box is never read for emptiness (its text is autosuggest, and Orca names no draft for its
//! empty composer); only a person in it stops a blind send, and then the line goes to the
//! notice-and-stash box. Refusing an unread Claude box arrests every wake into an idle pane (11-29).
//!
//! SETTINGS, NOT LITERALS. The host's name, its exe, its timeout, its placement order and its pane
//! folder all come from [`Settings`]; no adapter names a path or an order of its own
//! (DECISIONS.md "No hardcodes"). `seats.orca_place_order` and `seats.orca_pane_folder` are read at
//! the moment a placement runs, so a changed setting changes the answer with no code edit.

use std::collections::{BTreeMap, BTreeSet};

use crate::Error;

pub mod herdr;
pub mod leaders;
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
    /// The fleet global dir whose `.state/panetyped.jsonl` records every send a host built by [`host_of`] makes (gen3
    /// hosts `typing`), or `None` for settings bound to no fleet home (a test's keys), whose hosts record nothing.
    fn typed_record(&self) -> Option<std::path::PathBuf> {
        None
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

/// One pane as its host lists it (gen3 `__init__.py:5-13`, `orca.py:513-525`, `tmux.py:218-219`).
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
    /// Seconds since the pane last printed, when the host names a stamp.
    pub last_output_s: Option<f64>,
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

/// The composer read's provenance, carried beside the text (gen3 `DraftText`, `__init__.py:239-250`).
///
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
    /// The host returned an empty string with no rendered screen behind it, which cannot authorize a
    /// send (gen3 `DraftText` state `"unknown"`, `orca.py:775-776`).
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

/// A start request placed on a host (a subset of gen3 `harnesses.Start`). The host reads only the
/// folder it files under, the display title, and the command line it runs.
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
    /// The project's own pane folder, when the record names one (`seats.pane_project_folders`).
    pub folder: Option<String>,
    /// The seat this start is for. gen3 reads it from the launch env (`start.env["FLEET_CHAT_NAME"]`,
    /// `tmux.py:271-273`) because a `Start` there carries the whole env; this port's [`Start`] carries
    /// the name the env would hold, which is the one field a pane host reads from it (the tmux session
    /// name derives from it, and a start that names none refuses).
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

/// The pane-host protocol: the six slots every host answers, plus the optional ones a caller asks
/// with a capability check and goes without (gen3 `REQUIRED`/`OPTIONAL`, `__init__.py:196-200`).
///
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

    /// The pane's last `lines` lines, read now: the read an act decides on (a dialog it answers, a screen it waits on).
    fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError>;

    /// The pane's last `lines` lines for a look that types nothing (a tick's sensor, a walk's wall line): a host whose
    /// screen read is costly answers from a read up to `seats.pane_tail_ttl_s` old that any caller in this process made
    /// ([`orca::Orca`]'s screen cache); a host whose read is cheap reads now. A write into the pane drops its held screen.
    fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        self.tail(handle, lines)
    }

    /// Type `text` into the pane, then Enter unless `enter` is false.
    ///
    /// A plain adapter writes the keys the caller gave it. Every fleet caller reaches a pane through
    /// the gated facade ([`Gated`]), which reads the box first; `send` is the host's raw keystroke.
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError>;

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

    /// Close the dead tabs a seat left beside its live pane `used` (its lasting key): whole tabs with no process, titled
    /// exactly as one of `titles`. What was done, in words; empty when nothing was. A host without such tabs does nothing.
    fn close_dead_tabs(&self, _titles: &[String], _used: &str) -> String {
        String::new()
    }

    /// The text in the pane's input box, with its [`DraftState`] (optional: a host with no box read
    /// answers `None`). A host that cannot read the box answers `Err`, never an empty `Ok`.
    fn draft(&self, _handle: &str) -> Option<Draft> {
        None
    }

    /// Whether [`PaneHost::draft`] reads the composer field itself (Orca), not a screen row (tmux: a prompt glyph reads as
    /// text whatever is typed), so a one-key probe can prove the box empty (gen3 hosts `reads_composer`,
    /// `hosts/__init__.py:34`, `orca.py:443-444`, `tmux.py:139`; a host that names none reads as one, presence.py:214).
    fn reads_composer(&self) -> bool {
        true
    }

    /// The adapter has the conditional fold send [`PaneHost::send_fold_input`] (gen3 `send_fold_input`, an
    /// `OPTIONAL` slot, `hosts/__init__.py:39, 197`). Without it a fold's line goes through the read-then-send typer.
    fn conditional_send(&self) -> bool {
        false
    }

    /// A fold line's conditional send (gen3 `send_fold_input`, task/13046): re-prove that pane `pane` is live under the
    /// terminal leader `leader`, require its composer to still read `expected`, then send `text`. `Ok(true)`: the input
    /// went out; `Ok(false)`: the pane or the composer no longer matches and nothing was sent; `Err`: UNKNOWN, never a
    /// replay. `enter` false (the draft-stash keystroke) is refused by every adapter: none proves native stash custody.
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
    /// key of its own (the notice-and-stash box) asks it after that key.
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

    /// Host command that queues a line behind a pane's draft without touching it (`02b1c44e`).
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

    /// The tab proof the last `start` recorded for `handle`: `"tab"`, `"orphan"`, `"unknown"`, or `None`
    /// (gen3 `Orca.mount_of`, `orca.py:712-714`).
    fn mount_of(&self, _handle: &str) -> Option<String> { None }

    /// Where the last `start` put `handle`.
    fn landed(&self, _handle: &str) -> Landed { Landed::default() }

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

    /// The host's live per-provider rate-limit state: its `account list` `result` block, each Claude account row carrying
    /// `login` ([`ratelimits::account_login`]) (optional: `None` is a host that keeps none, which a caller skips; gen3
    /// `rate_limits`, orca.py:1047-1059). `refresh` false asks for the held state with no usage refresh of stale accounts.
    fn rate_limits(&self, _timeout: Option<f64>, _refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
        None
    }

    /// Each Claude config copy the host keeps under its account stores, `~` in its settings read as `user_home` (optional:
    /// a host that keeps none answers empty; gen3 `kept_copies`, orca.py:1166-1179).
    fn kept_copies(&self, _user_home: &std::path::Path) -> Vec<std::path::PathBuf> {
        Vec::new()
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

/// Build the host a setting or a record's `pane_host` names.
///
/// A name is `<adapter>` or `<adapter>@<node>` (gen3 `__init__.py:678-708`): the node form loads the
/// adapter, which must be able to reach a node's panes. An unknown name is a refusal that names it,
/// never a default host.
pub fn host_of(settings: &dyn Settings, name: &str) -> Result<Box<dyn PaneHost>, HostError> {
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

/// The caller's environment word that names the adapter in effect, or turns it off (`none`, `off`).
pub const METAHARNESS_ENV: &str = "FLEET_METAHARNESS";

/// [`detect`] for a caller whose own environment may name the adapter (gen3 fleetd/harness.py `detect`): the one `word` names
/// ([`METAHARNESS_ENV`] in the caller's environment, trimmed and lower-cased here), else `seats.pane_host`. None when the
/// word turns it off or this box cannot reach it; Err when the setting or the host does not read, or it names a node's.
pub fn detect_for(settings: &dyn Settings, word: &str) -> Result<Option<DetectedHost>, &'static str> {
    let word = word.trim().to_ascii_lowercase();
    if turned_off(&word) { return Ok(None); }
    let name = if word.is_empty() { settings.text("seats.pane_host").map_err(|_| "cli.run.harness.setting")? } else { word };
    if name.contains('@') { return Err("cli.run.harness.remote_host"); }
    match host_of(settings, &name) {
        Ok(built) => Ok(built.present().then_some((name, built))),
        Err(HostError::NotFound(_)) => Ok(None),
        Err(_) => Err("cli.run.harness.host"),
    }
}

fn turned_off(word: &str) -> bool { matches!(word.trim().to_ascii_lowercase().as_str(), "none" | "off") }

/// One look at a pane host's panes: each bound pane's handle and folder (gen3 fabd/workcustody.py `panes`, its `pane_inventory`).
/// The one reading a remover of rooms asks; [`PaneCensus::at`] answers each room from it. The default is a host with no pane.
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
            return if turned_off(word) { Ok(PaneCensus::default()) } else { Err("metaharness CLI identity unavailable; pane inventory UNKNOWN".to_owned()) };
        };
        let mut rows = Vec::new();
        for (handle, cwd) in host.worktree_inventory().map_err(|why| format!("metaharness pane list unavailable: {why}"))? {
            let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { continue };
            if !cwd.starts_with('/') { return Err(format!("metaharness pane list unavailable: pane {handle} names no absolute folder ({cwd:?})")); }
            rows.push((if handle.is_empty() { "?".to_owned() } else { handle }, real(&cwd)));
        }
        Ok(PaneCensus(rows))
    }

    /// The panes bound to `room` or below it.
    pub fn at(&self, room: &std::path::Path) -> Vec<String> {
        let want = real(&room.to_string_lossy());
        self.0.iter().filter(|(_, at)| at.starts_with(&want)).map(|(handle, _)| handle.clone()).collect()
    }
}

/// A built host that records what it types and confirms each line it submits (gen3 hosts/__init__.py `typing`, `_Typed`):
/// every `send` and fold-line send of text writes one row to the typed record (`fleetd_infra::panetyped`) before the keys
/// go, so the owner-words readers read fleet's typing as fleet's; and a line sent with Enter is read back off the screen
/// ([`submitted`]), typed one more Enter while it still sits in the box, and its verdict written as a second row. [`host_of`]
/// wraps every adapter it builds, the one place every adapter is built, so a new adapter records and confirms without
/// asking. Every other slot is the adapter's own: a slot added to [`PaneHost`] is forwarded here.
///
/// NO SEND GOES INTO A QUESTION (12-15 05:19Z-05:37Z, four Claude seats at "This session belongs to another account"): a
/// fresh screen is read before every send, a key as much as a line, and while it waits on a `seats.blocking_prompts`
/// question ([`crate::cliprompt::asking`]) the send is refused under [`crate::cliprompt::ASKING`] with nothing written and
/// nothing recorded as typed. Only [`PaneHost::answer`] types there. A screen that does not read refuses nothing, as
/// gen3's typers read none.
pub struct Typing {
    inner: Box<dyn PaneHost>,
    global: std::path::PathBuf,
    submit: Submit,
    questions: Vec<crate::cliprompt::Prompt>,
}

impl Typing {
    /// `inner` as [`host_of`] wraps every adapter it builds, under `settings`.
    pub(crate) fn over(inner: Box<dyn PaneHost>, global: std::path::PathBuf, settings: &dyn Settings) -> Typing {
        Typing { inner, global, submit: Submit::from_settings(settings), questions: crate::cliprompt::guarding(settings) }
    }

    /// Refuse a send while the pane's screen, read now, waits on its CLI's own question.
    fn unasked(&self, handle: &str) -> Result<(), HostError> {
        if self.questions.is_empty() {
            return Ok(());
        }
        match self.inner.tail(handle, SUBMIT_TAIL_LINES).ok().as_deref().and_then(|screen| crate::cliprompt::asking(screen, &self.questions)) {
            Some(prompt) => Err(HostError::coded(crate::cliprompt::unsent(prompt), crate::cliprompt::ASKING)),
            None => Ok(()),
        }
    }

    fn typed(&self, via: &str, to: &str, text: &str) {
        fleetd_infra::panetyped::record_quietly(&self.global, &format!("{}/{via}", self.inner.name()), Some(to), text);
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
        fleetd_infra::panetyped::record_submitted_quietly(&self.global, &via, Some(handle), text, fleetd_infra::panetyped::Submitted { submitted: verdict, enters, proof });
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
    fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> { self.inner.tail(handle, lines) }
    fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> { self.inner.tail_held(handle, lines) }
    fn answer(&self, handle: &str, keys: &str) -> Result<(), HostError> {
        self.typed("answer", handle, keys);
        self.inner.send(handle, keys, false)
    }
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        self.unasked(handle)?;
        self.typed("send", handle, text);
        if !enter || self.submit.settle_s <= 0.0 || text.trim().is_empty() {
            return self.inner.send(handle, text, enter);
        }
        let receipt = self.inner.send_submit(handle, text)?;
        self.confirm(handle, text, receipt);
        Ok(())
    }
    fn confirm_submitted(&self, handle: &str, text: &str) -> Option<bool> {
        if self.submit.settle_s <= 0.0 || text.trim().is_empty() {
            return None;
        }
        self.confirm(handle, text, None)
    }
    fn stop(&self, handle: &str) -> Result<(), HostError> { self.inner.stop(handle) }
    fn stop_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, HostError> { self.inner.stop_in_place(handle, within_s) }
    fn stop_owned(&self, pane: &Pane, within_s: f64, owns: &dyn Fn(i32, i32) -> bool) -> Result<Stopped, HostError> {
        self.inner.stop_owned(pane, within_s, owns)
    }
    fn close_dead_tabs(&self, titles: &[String], used: &str) -> String { self.inner.close_dead_tabs(titles, used) }
    fn draft(&self, handle: &str) -> Option<Draft> { self.inner.draft(handle) }
    fn reads_composer(&self) -> bool { self.inner.reads_composer() }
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
    fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> { self.inner.replace(handle, start) }
    fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> { self.inner.worktree_inventory() }
    fn rate_limits(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<serde_json::Value, HostError>> {
        self.inner.rate_limits(timeout, refresh)
    }
    fn kept_copies(&self, user_home: &std::path::Path) -> Vec<std::path::PathBuf> { self.inner.kept_copies(user_home) }
    fn projects(&self) -> Option<Result<Vec<Project>, HostError>> { self.inner.projects() }
    fn remove_project(&self, id: &str) -> Result<(), HostError> { self.inner.remove_project(id) }
}

/// How a typed line is confirmed submitted ([`submitted`]): `settle_s` (`seats.submit_settle_s`) is how long after its
/// Enter the screen is read, and again after each extra Enter; `enters` (`seats.submit_enters`) is how many extra Enters
/// a line that still sits in the box is given. A `settle_s` of 0 confirms nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Submit {
    pub settle_s: f64,
    pub enters: u32,
}

/// `seats.submit_settle_s` and `seats.submit_enters`'s shipped values, held when a key does not read.
const SUBMIT_SETTLE_S_DEFAULT: f64 = 1.0;
const SUBMIT_ENTERS_DEFAULT: u32 = 1;
/// The screen rows read for the input box: a box holding a 1400-character line wraps to about 15 rows, and the footer
/// under it (model, mode, background tasks) is up to about 10 more.
pub(crate) const SUBMIT_TAIL_LINES: usize = 60;
/// How many of the box's first non-blank characters must stand in the typed line for the box to read as holding it.
const SUBMIT_HEAD_CHARS: usize = 32;

impl Submit {
    /// The bounds from settings; a key that does not read (a settings layer that cannot name it) holds its shipped value,
    /// and an out-of-range value is clamped into the setting's own range.
    pub fn from_settings(settings: &dyn Settings) -> Self {
        let settle_s = settings.number("seats.submit_settle_s").ok().filter(|s| s.is_finite()).map_or(SUBMIT_SETTLE_S_DEFAULT, |s| s.clamp(0.0, 30.0));
        let enters = settings.count("seats.submit_enters").map_or(SUBMIT_ENTERS_DEFAULT, |n| n.clamp(0, 5) as u32);
        Submit { settle_s, enters }
    }
}

/// Claude Code's input box on `screen`: the rows from a `❯` row under a rule down to the next rule, the glyph dropped.
fn claude_box(screen: &str) -> Option<String> {
    const PROMPT: char = '\u{276f}';
    let rule = |row: &str| {
        let row = row.trim();
        !row.is_empty() && row.chars().all(|c| c == '\u{2500}')
    };
    let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let top = (1..rows.len()).rev().find(|&i| rows[i].starts_with(PROMPT) && rule(rows[i - 1]))?;
    let bottom = (top + 1..rows.len()).find(|&i| rule(rows[i]))?;
    Some(rows[top..bottom].join(" ")[PROMPT.len_utf8()..].to_owned())
}

/// THE TYPED LINE LEAVES THE BOX (12-12 18:01:47Z, owner 18:04Z "this was stuck in your input box, the system never pressed
/// enter?"). The beacon reach line typed into a lead seat's pane, between two of its turns, was written with its Enter
/// and Orca answered `accepted`; the line sat in Claude Code's input box until the owner added his words and pressed Enter
/// at 18:04:31Z. Orca's `accepted` is that the bytes reached the pane, not that the harness took the line, so the
/// screen is read: `settle_s` after the Enter, a box still holding the line is given one more Enter, up to `enters` times.
/// A Claude Code box that is busy queues a submitted line and empties, so an empty box is a line taken, mid-turn or not.
///
/// `(Some(true), n)`: the box no longer holds the line after `n` extra Enters. `(Some(false), n)`: it still does after
/// all `n`. `(None, n)`: no box read (the screen did not read, or frames no input box this reads), and no Enter typed
/// past that point: a key into a screen that is not proved to show the line could answer a dialog. A screen at one of
/// `questions` reads no box either, even with the line still drawn in the box above it: the line's own Enter opened it.
pub fn submitted(host: &dyn PaneHost, handle: &str, line: &str, submit: Submit, questions: &[crate::cliprompt::Prompt], sleep: &mut dyn FnMut(f64)) -> (Option<bool>, u32) {
    let mut enters = 0;
    loop {
        sleep(submit.settle_s);
        let screen = host.tail(handle, SUBMIT_TAIL_LINES).ok().filter(|screen| crate::cliprompt::asking(screen, questions).is_none());
        match screen.and_then(|screen| holds_line(&screen, line)) {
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

/// Whether the input box on `screen` holds `line`: `None` when the screen frames no input box this reads, `Some(false)` for an
/// empty box or one holding other text, `Some(true)` when the box's first non-blank characters stand in the line (compared
/// with all white space dropped, so the box's wrapping cannot split a word apart), or the box shows only the harness's own
/// `[Pasted text #N]` placeholder for it. The box is Claude Code's (a `❯` row under a rule, the rows down to the next
/// rule), else any box the screen composers read (`orca::screen_box`: pi's ruled box, OpenCode's, grok's, Devin's,
/// cursor-agent's): 12-12 18:52Z pi's box in fleet-rebuild-qwen's pane held 1410 characters of lines fleet typed there.
pub fn holds_line(screen: &str, line: &str) -> Option<bool> {
    let squeeze = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let held = squeeze(&match claude_box(screen) {
        Some(held) => held,
        None => orca::screen_box(screen)?,
    });
    if held.is_empty() {
        return Some(false);
    }
    if held.starts_with("[Pastedtext#") && held.ends_with(']') {
        return Some(true);
    }
    let head: String = held.chars().take(SUBMIT_HEAD_CHARS).collect();
    Some(squeeze(line).contains(&head))
}

/// Whether `screen` draws an input box [`holds_line`] reads, empty or not.
pub(crate) fn shows_input_box(screen: &str) -> bool {
    claude_box(screen).is_some() || orca::screen_box(screen).is_some()
}

/// The host `seats.pane_host` names, when its `present()` says this box can reach it.
///
/// A host that is absent here is `Ok(None)` — an answer, not an error; a host that would not build is
/// the error.
///
/// The name and the box travel together as [`DetectedHost`] so the tuple type names them.
pub type DetectedHost = (String, Box<dyn PaneHost>);

/// The handles [`reattach_orphans`] reattached, and the `(handle, why)` of those it could not.
pub type ReattachOutcome = (Vec<String>, Vec<(String, String)>);

pub fn detect(settings: &dyn Settings) -> Result<Option<DetectedHost>, HostError> {
    let name = settings.text("seats.pane_host")?;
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

/// A valid adapter name: lowercase, starts with a letter, at most 32 characters
/// (gen3 `NAME`, `__init__.py:140`).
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

// ---------------------------------------------------------------------------------------------
// The presence check and the hold gate (gen3 presence.py, holdtell.py)
// ---------------------------------------------------------------------------------------------

/// Why a send may not type blind into a pane, or `Pass` when it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// The box is empty (or only placeholder chrome): type as the caller asked.
    Pass,
    /// A person is in a Claude Code pane: hand the line to the notice-and-stash box.
    Box {
        /// Why a person is present (a proven owner prompt, or the box changing between two reads).
        why: String,
        /// The text the box holds now, or `None` when the box did not read (UNKNOWN, never "").
        held: Option<String>,
    },
    /// A pane whose box counts is not proven empty (unreadable, unknown, or holding text): no send.
    Refuse {
        /// Why the read failed, for the answer the caller returns.
        why: String,
    },
}

/// The placeholder chrome a Claude Code composer shows in an EMPTY box, which is no draft
/// (gen3 `_pane.PLACEHOLDERS`, `rungs/_pane.py`).
pub fn is_placeholder_chrome(text: &str) -> bool {
    let flat = collapse_blanks(text);
    flat.is_empty() || flat.eq_ignore_ascii_case("press up to edit queued messages")
}

/// Text with every run of blanks collapsed to one space and the ends trimmed (gen3
/// `_pane.holds_text` and `presence.fold`'s one-space fold, `presence.py:58-60`).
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
///
/// gen3 `_pane.holds_text` (`rungs/_pane.py:263-266`).
pub fn holds_text(draft: &str) -> bool {
    if is_placeholder_chrome(draft) {
        return false;
    }
    !collapse_blanks(draft).is_empty() && collapse_blanks(draft).to_lowercase() != "press up to edit queued messages"
}

/// The one decision every fleet send makes before it types: may this send be blind?
///
/// THE DECISION is gen3 `recut.type_into_empty` (`recut.py:85-122`), the one typer every fleet send
/// goes through, and it splits on the agent:
/// 1. A Claude Code pane's box is NEVER read for emptiness (`recut.py:65-78`; owner 2026-11-21 20:25Z:
///    its text is grey autosuggest that typing replaces). Orca names no draft for an EMPTY Claude
///    composer, so a Missing, null or failed read there is the idle pane, not a reason to refuse: gen3
///    refused on it once and every automatic fold's `/resume` sat until switched by hand (11-29,
///    `presence.py:24-31`). Only a person in the pane (`person`, from [`attended`]) stops the blind
///    send, and then the line goes through the notice-and-stash box ([`Gate::Box`]).
/// 2. Every other agent (or an agent the host does not name, `recut.py:40-48`) is typed into only
///    when its box is PROVEN empty: an unreadable, Missing, null or non-string read is
///    [`Gate::Refuse`] (UNKNOWN, never empty: `recut.py:76-77`), and any text, blanks included, is a
///    refusal too (`recut.py:78`; panewake answers it "held"). `person` is not consulted for these
///    panes: gen3 asks presence only of a Claude pane (`recut.py:110`).
///
/// `draft` is the box read; `agent` the CLI the host names in the pane; `person` why a person is
/// seen (from [`attended`]).
pub fn gate_send(draft: &Draft, agent: Option<&str>, person: Option<String>) -> Gate {
    if !draft_counts(agent) {
        return match person {
            Some(why) => Gate::Box {
                why,
                held: match draft {
                    Ok((text, state)) if state.is_string() => Some(text.clone()),
                    _ => None,
                },
            },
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
            why: format!("the pane's input box is unknown (draft {state:?})"),
        },
        Err(err) => Gate::Refuse {
            why: format!("the pane's input box could not be read ({err})"),
        },
    }
}

/// The agents whose box text is never a person's draft (gen3 `SUGGESTING`, `__init__.py:261`): a Claude
/// Code pane's is grey autosuggest. Whether a person is in such a pane stays [`attended`]'s question.
///
/// pi is not one (12-12). gen3 d70a75d3a1fc put it here because Orca names no draft for a pi pane, so every typed
/// line refused on "its input box is unknown"; but pi draws no suggestion, its box text is a person's typing, and the
/// entry only ever matched a pane whose host names the agent `pi`: a pane fleet's relaunch opened names none, its
/// record's harness `vendor-cli` answered, and the first turn still refused (fleet-rebuild-qwen 12-12 07:51Z and
/// 08:47Z, its relaunch log). pi's box is read off its screen instead (`ScreenBox::Ruled`), so an empty one is
/// proven empty and a typed one is kept, whatever the host names the pane.
pub const SUGGESTING: [&str; 3] = ["claude", "claude-native", "claude-proxy"];

/// Whether a draft read in a pane running `agent` may hold a person's typing: false for a Claude
/// Code pane (gen3 `draft_counts`, `__init__.py:405-408`).
pub fn draft_counts(agent: Option<&str>) -> bool {
    match agent {
        Some(name) => !SUGGESTING.contains(&name.trim().to_lowercase().as_str()),
        None => true,
    }
}

/// The live pane row a census process sits in, or `None` (gen3 `pane_of`, `hosts/__init__.py:418-433`).
///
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

/// The reasons a person is present in a pane, or `None` (gen3 `presence.attended`, `presence.py:114-133`).
///
/// (a) A proven owner prompt in the pane's own transcript inside `seats.presence_prompt_s`; (b) the
/// box changing between two reads `seats.presence_settle_s` apart. `read` is the host's draft read;
/// one that fails proves nobody, exactly as gen3's bare `except` does (`presence.py:126-130`).
///
/// The clock and sleep are parameters so the decision is deterministic under test: `now` is epoch
/// seconds and `sleep` advances the caller's clock by `seats.presence_settle_s`.
pub fn attended(
    read: &mut dyn FnMut() -> Draft,
    owner_prompt_at: Option<f64>,
    transcript_prompt_s: Option<f64>,
    settle_s: f64,
    now: f64,
    sleep: &mut dyn FnMut(f64),
) -> Option<String> {
    // (a) gen3 `presence.py:117-122`: `owner_prompt_at` is the epoch of the newest proven owner prompt in
    // the pane's own transcript (gen3 `owner_prompted_at`); reading the transcript is the caller's
    // (sessions, B10), and `None` is "no transcript or no proven prompt", which proves nobody.
    if let (Some(window), Some(at)) = (transcript_prompt_s, owner_prompt_at) {
        let ago = now - at;
        if window > 0.0 && ago < window {
            return Some(format!(
                "the owner prompted in this pane {}s ago (seats.presence_prompt_s {window}s)",
                ago.max(0.0) as i64
            ));
        }
    }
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

/// The bracketed notice the box writes into a person's composer (gen3 `presence.OPEN`/`CLOSE`,
/// `presence.py:47`). Machine text inside a human channel.
pub const BOX_OPEN: char = '\u{27E6}';
/// The notice's closing bracket (gen3 `presence.CLOSE`).
pub const BOX_CLOSE: char = '\u{27E7}';
/// The harness's own stash key, backspace, line-clear, and Enter (gen3 `presence.py:48`).
const BOX_STASH: &str = "\u{13}";
const BOX_BACKSPACE: &str = "\u{7f}";
const BOX_CLEAR: &str = "\u{15}";
const BOX_ENTER: &str = "\r";
/// Measured on 11-18: a key the harness has not drawn yet is not in the next read (gen3 `KEY_SETTLE_S`,
/// `presence.py:51`).
pub(crate) const KEY_SETTLE_S: f64 = 0.35;
/// The box's own poll while a person has the grace, and the pause that counts as done typing (gen3
/// `POLL_S`/`PAUSE_S`, `presence.py:53`).
const BOX_POLL_S: f64 = 3.0;
const BOX_PAUSE_S: f64 = 6.0;
/// What the box answers when the person used the grace to send their own message (gen3 `SENT`,
/// `presence.py:55`).
pub const BOX_SENT: &str = "the person sent their message; a turn is running";

/// Text with every blank removed, the fold the box compares with (gen3 `presence.fold`, `presence.py:58-60`).
fn box_fold(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Raw text typed after `notice` in `held`, or `None` when `notice` is absent (gen3 `d3d974b0`).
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

/// Where the box's clock and sleeps come from: the caller's, so a test is deterministic (gen3
/// `presence.boxed_send`'s `sleep`/`clock` parameters).
pub struct BoxClock<'a> {
    /// Sleep `s` seconds and advance [`BoxClock::now`] by the same, as gen3's `sleep` seam does.
    pub sleep: &'a mut dyn FnMut(f64),
    /// The clock, in seconds, monotonic across one box call (gen3's `clock` seam).
    pub now: &'a mut dyn FnMut() -> f64,
}

/// Type `text` and Enter into a pane a person is in, through the notice-and-stash box (gen3
/// `presence.boxed_send`, `presence.py:136-222`). `Ok(())` when it sent, `Err(why)` when it did not.
///
/// THE BOX, each step measured on 11-18 (`presence.py:15-29`): `x` then backspace is net zero and clears
/// a suggestion, so a box that reads exactly `x` after it held only a suggestion; a bracketed notice says
/// the box is needed in `seats.box_grace_s` (until the person pauses, never past `seats.box_cap_s`); a box
/// that empties meanwhile is the person sending their own message, and nothing is typed; the notice is
/// taken back out with backspaces, then Ctrl+S stashes whatever was there, and Ctrl+U clears a box the
/// stash did not empty; the line is typed, and Enter goes only when the box reads exactly that line.
///
/// A BOX THE HOST CANNOT READ IS NEVER A REFUSAL (11-29, `presence.py:24-31`): an unread box gets the
/// notice and the whole grace, the notice is taken back out, the stash sets aside whatever was there
/// (nothing, in an empty box), and the line and Enter go in without the read-back.
///
/// `stash=false` is for a line that must never set a person's text aside (a fold's post-resume continue
/// line): a box the one-key probe does not prove empty refuses with no notice, no Ctrl+S and nothing typed
/// (`presence.py:140-143`).
///
/// `ready`, when given, is the caller's last check (gen3 `ready`, `presence.py:233-236`): it runs once the box is set
/// aside and before the line is typed, and answers why not (nothing of the line is typed and the stash is given back)
/// or `None`. A fold's continue line passes its custody re-proof here.
///
/// `limits` answers `(seats.box_grace_s, seats.box_cap_s)`, asked only once the box holds text and may be set
/// aside (`presence.py:196-198`): a box the probe proves empty never reads them.
// The parameters are gen3 `presence.boxed_send`'s own (presence.py:136-222), its `setting` read as
// `limits`; a context struct would break the 1:1 parity this port keeps with the function it mirrors.
#[allow(clippy::too_many_arguments)]
pub fn boxed_send(host: &dyn PaneHost, handle: &str, text: &str, grace_s: f64, cap_s: f64, why: &str, stash: bool, clock: &mut BoxClock<'_>) -> Result<(), String> {
    boxed_send_ready(host, handle, text, grace_s, cap_s, why, stash, clock, None)
}

#[allow(clippy::too_many_arguments)]
pub fn boxed_send_ready(host: &dyn PaneHost, handle: &str, text: &str, grace_s: f64, cap_s: f64, why: &str, stash: bool, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Result<(), String> {
    boxed_send_limits(host, handle, text, &mut || Ok((grace_s, cap_s)), why, stash, clock, ready)
}

/// [`boxed_send_ready`] with gen3's lazy `setting` read: `limits` answers `(seats.box_grace_s, seats.box_cap_s)` and is
/// asked only once the box holds text and may be set aside (`presence.py:196-198`), so a box the probe proves empty
/// never reads them (a fold's continue line, foldresume.rs).
#[allow(clippy::too_many_arguments)]
pub fn boxed_send_limits(host: &dyn PaneHost, handle: &str, text: &str, limits: &mut dyn FnMut() -> Result<(f64, f64), String>, why: &str, stash: bool, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Result<(), String> {
    let read = |host: &dyn PaneHost| -> Option<String> { match host.draft(handle) { Some(Ok((v, st))) if st.is_string() => Some(v), _ => None } };
    let keys = |host: &dyn PaneHost, k: &str, clock: &mut BoxClock<'_>| -> Result<(), String> {
        host.send(handle, k, false).map_err(|e| e.to_string())?; (clock.sleep)(KEY_SETTLE_S); Ok(())
    };
    let clear = |host: &dyn PaneHost, clock: &mut BoxClock<'_>| -> Result<bool, String> {
        for _ in 0..60 { if box_fold(&read(host).unwrap_or_default()).is_empty() { return Ok(true); } keys(host, BOX_CLEAR, clock)?; }
        Ok(box_fold(&read(host).unwrap_or_default()).is_empty())
    };
    let (mut stashed, mut alone, mut seen) = (false, false, read(host));
    if seen.as_deref().map(|s| !box_fold(s).is_empty()).unwrap_or(true) {
        keys(host, "x", clock)?;
        let probe = read(host);
        keys(host, BOX_BACKSPACE, clock)?;
        if probe.as_deref().map(box_fold).as_deref() == Some("x") { seen = Some(String::new()); }
        else if seen.is_some() || probe.is_some() { seen = read(host); }
    }
    if seen.as_deref().map(|s| !box_fold(s).is_empty()).unwrap_or(true) {
        if !stash { return Err("its input box holds text or could not be proved empty; nothing was typed or set aside".to_owned()); }
        let (grace_s, cap_s) = limits()?;
        if grace_s > 0.0 {
            let notice = format!(" {BOX_OPEN}fleet\u{b7}notice: this box is needed in {grace_s}s for {why}. Send your message or leave it; it is set aside and comes back.{BOX_CLOSE}");
            keys(host, &notice, clock)?;
            let (start, mut changed, mut last) = ((clock.now)(), (clock.now)(), read(host));
            let mut named = seen.is_some() || last.is_some();
            loop {
                (clock.sleep)(BOX_POLL_S);
                let (now, cur) = ((clock.now)(), read(host));
                if cur.as_deref().map(|s| box_fold(s).is_empty()).unwrap_or(false) && (cur.is_some() || named) { return Err(BOX_SENT.to_owned()); }
                named = named || cur.is_some();
                if cur != last { last = cur; changed = now; }
                if (now - start >= grace_s && now - changed >= BOX_PAUSE_S) || now - start >= cap_s { break; }
            }
            let held = read(host);
            let typed = held.as_deref().and_then(|s| after_notice(s, &notice));
            if held.is_none() || typed.is_some() {
                keys(host, &BOX_BACKSPACE.repeat(notice.chars().count() + typed.as_deref().map_or(0, |t| t.chars().count())), clock)?;
                if let Some(t) = typed.as_deref().filter(|t| !t.is_empty()) { keys(host, t, clock)?; }
            }
            alone = seen.is_none() && held.as_deref().map(box_fold).as_deref() == Some(&box_fold(&notice));
        }
        if !alone {
            keys(host, BOX_STASH, clock)?;
            stashed = true;
            if read(host).map(|s| !box_fold(&s).is_empty()).unwrap_or(false) && !clear(host, clock)? { return Err("the box would not clear".to_owned()); }
        }
    }
    if let Some(check) = ready {
        if let Err(refused) = check((clock.now)()) {
            if stashed { keys(host, BOX_STASH, clock)?; }
            return Err(refused);
        }
    }
    keys(host, text, clock)?;
    if read(host).as_deref().map(|s| box_fold(s) != box_fold(text)).unwrap_or(false) {
        clear(host, clock)?;
        if stashed { keys(host, BOX_STASH, clock)?; }
        return Err("the box did not read exactly the line".to_owned());
    }
    keys(host, BOX_ENTER, clock)?;
    host.confirm_submitted(handle, text);
    Ok(())
}

/// The box's text after the one-key probe: `Some("")` when it proved empty, else what it reads (`None`: unread). gen3
/// presence.py `_probe` (at 44710a080e): an empty box answers at once; otherwise one `x` replaces a suggestion and makes an
/// empty Orca composer name itself, so a box that reads exactly the key held no typing, and the key is taken back out
/// either way.
pub(crate) fn box_probe(host: &dyn PaneHost, handle: &str, clock: &mut BoxClock<'_>) -> Result<Option<String>, HostError> {
    let seen = box_read(host, handle);
    if seen.as_deref().is_some_and(|s| box_fold(s).is_empty()) {
        return Ok(seen);
    }
    box_keys(host, handle, "x", clock)?;
    let probe = box_read(host, handle);
    box_keys(host, handle, BOX_BACKSPACE, clock)?;
    if probe.as_deref().map(box_fold).as_deref() == Some("x") {
        return Ok(Some(String::new()));
    }
    Ok(if seen.is_some() || probe.is_some() { box_read(host, handle) } else { None })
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

/// Wait up to `wait_s` for pane `handle`'s box to hold no person's text, never setting it aside or clearing it:
/// `Ok(None)` once it holds none, `Ok(Some(why))` naming the draft when it still holds one, `Err` when the host refused a
/// key. For a typer whose line ends the session (`fleet seat relaunch --now`'s exit), where the box's Ctrl+S stash would
/// come back only after a submit the exit never reaches, and Ctrl+U deletes the text.
///
/// gen3 presence.py `wait_empty` (:196-260, 44710a080e). THE CASE (12-06 6:00pm and 6:05pm PT, a lead seat):
/// `relaunch --now` typed Escape, Ctrl+U and `/exit` while the owner was typing in that pane; `/exit` landed inside his
/// message both times and the relaunch did nothing.
///
/// A host with no box read waits on nothing. Proved empty, or unread: `None` at once (a box the host cannot read is never
/// a refusal). A screen-row host ([`PaneHost::reads_composer`] false) cannot prove a draft, so it waits for the row to
/// hold still between two reads `settle_s` apart and types nothing. A composer that holds text gets the bracketed
/// notice; the wait ends when the person sends their message (the box empties) or clears it to the notice alone (which
/// is taken back out). Past `wait_s` the notice is taken back out, the person's text is left exactly as it was, and the
/// answer names it.
pub fn wait_empty(host: &dyn PaneHost, handle: &str, wait_s: f64, why: &str, wait_key: &str, settle_s: f64, clock: &mut BoxClock<'_>) -> Result<Option<String>, HostError> {
    if host.draft(handle).is_none() {
        return Ok(None);
    }
    let wait_s = wait_s.max(0.0);
    let deadline = (clock.now)() + wait_s;
    if !host.reads_composer() {
        let mut last = box_read(host, handle);
        while let Some(held) = last.filter(|s| !box_fold(s).is_empty()) {
            let left = deadline - (clock.now)();
            if left <= 0.0 {
                return Ok(Some(format!("its input row kept changing for {wait_s:.0}s ({wait_key}), so a person may be typing there; nothing was typed over it")));
            }
            (clock.sleep)(settle_s.min(left));
            let cur = box_read(host, handle);
            if cur.as_deref().is_none_or(|c| box_fold(c) == box_fold(&held)) {
                return Ok(None);
            }
            last = cur;
        }
        return Ok(None);
    }
    let seen = match box_probe(host, handle, clock)? {
        Some(s) if !box_fold(&s).is_empty() => s,
        _ => return Ok(None),
    };
    let notice = format!(" {BOX_OPEN}fleet\u{b7}notice: {why} needs this box empty; it waits up to {}s and never clears or sets aside your text. Send your message or clear the box.{BOX_CLOSE}", wait_s as i64);
    box_keys(host, handle, &notice, clock)?;
    let mut named = true;
    loop {
        let left = deadline - (clock.now)();
        let cur = box_read(host, handle);
        let emptied = cur.as_deref().is_some_and(|c| box_fold(c).is_empty());
        if emptied || (cur.is_none() && named && box_probe(host, handle, clock)?.as_deref() == Some("")) {
            return Ok(None);
        }
        named = cur.is_some();
        if cur.as_deref().is_some_and(|c| box_fold(c) == box_fold(&notice)) {
            box_keys(host, handle, &BOX_BACKSPACE.repeat(notice.chars().count()), clock)?;
            let cleared = box_read(host, handle).as_deref().is_none_or(|s| box_fold(s).is_empty()) || box_probe(host, handle, clock)?.as_deref() == Some("");
            return Ok((!cleared).then(|| "the box would not clear of fleet's own notice".to_owned()));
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
        // backspaced; an unread box gets the notice's own length, as `boxed_send` does).
        let after = typed.as_deref().unwrap_or("");
        box_keys(host, handle, &BOX_BACKSPACE.repeat(notice.chars().count() + after.chars().count()), clock)?;
        if !after.is_empty() {
            box_keys(host, handle, after, clock)?;
        }
    }
    Ok(Some(format!("its input box holds a person's draft ({} chars: \"{}\"), which fleet never types over or clears; it waited {wait_s:.0}s ({wait_key}) for the box to empty, and the draft is left as it was", seen.chars().count(), box_clip(&seen, 40))))
}

// ---------------------------------------------------------------------------------------------
// The hold gate before typing (gen3 holdtell.py)
// ---------------------------------------------------------------------------------------------

/// What the hold gate reads about a seat: whether it is held, and its episode token.
///
/// gen3's `Seats.hold_episode` (`fleetd/seats/state.py`) is the one light read of every hold (rest,
/// wanted-down, wall park, freeze, stated wall). The `record`/`facts` lane supplies it; this module
/// owns the gate's decision, which is the part every typer shares.
pub trait Holds {
    /// `(why, episode)` when the seat must not be typed into now, else `(None, None)`.
    ///
    /// An `Err` is a hold record that did not read; the gate treats it as a hold (fail closed), the
    /// same rule gen3 `holdtell.refuse` keeps (`holdtell.py:40-49`).
    fn hold_episode(&self, seat: &str) -> Result<(Option<String>, Option<String>), HostError>;
}

/// The hold gate's answer: may a typer type into `seat` now?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// Not held: the caller types.
    Clear,
    /// Held: the caller types NOTHING and tells the lead once per episode (gen3 `holdtell.tell`).
    Held {
        /// Why the seat is held.
        why: String,
        /// The episode token: a lead is told once per `(seat, token)`.
        episode: String,
    },
}

/// The one-call hold gate every pane typer shares (gen3 `holdtell.refuse`, `holdtell.py:35-49`).
///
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
            // No episode token: the why's own words, its ages collapsed, name one episode
            // (gen3 `holdtell.tell`, `holdtell.py:70`).
            episode: token.unwrap_or_else(|| episode_of(&why)),
            why,
        },
        Err(_) => Hold::Held {
            why: "its hold record did not read".to_owned(),
            episode: "hold-unread".to_owned(),
        },
    }
}

/// A stable episode token from a hold's words, collapsing numbers so "read 3m ago" and "read 9m ago"
/// name one episode (gen3 `holdtell.tell`, `holdtell.py:70`).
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
    presence_prompt_s: Option<f64>,
    settle_s: f64,
    owner_prompt_at: Option<f64>,
    now: f64,
    box_grace_s: f64,
    box_cap_s: f64,
    harness: Option<String>,
}

/// The answer a gated send gives: typed, held, or refused with a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// The keys went out (blind, or through the box).
    Sent,
    /// The seat is held: nothing was typed. `episode` is the token the caller tells the lead once by
    /// (gen3 `holdtell.tell`, keyed `seat-hold:<seat>:<token>`).
    Held { why: String, episode: String },
    /// The pane's box could not be read: nothing was typed (fail closed).
    Refused(String),
    /// A person is in the pane and the caller asked for a blind send: nothing was typed.
    Present(String),
}

impl<'a> Gated<'a> {
    /// Wrap a host with the hold gate and the presence windows.
    pub fn new(
        host: &'a dyn PaneHost,
        holds: Option<&'a dyn Holds>,
        presence_prompt_s: Option<f64>,
        settle_s: f64,
    ) -> Self {
        Self {
            host,
            holds,
            presence_prompt_s,
            settle_s,
            owner_prompt_at: None,
            now: 0.0,
            box_grace_s: 0.0,
            box_cap_s: 0.0,
            harness: None,
        }
    }

    /// The harness the typed seat's record names (`claude-proxy`, `claude-native`, `vendor-cli`): the agent a send judges
    /// the pane by when the host names none and does not call it a bare shell (gen3 `Hosts.agent` -> `recorded_harness`).
    /// A pane fleet's relaunch or restart opened lists no agent in Orca (12-05, an ocgo seat), so a Claude Code box's grey
    /// autosuggest read as a person's draft and `fleet seat type` refused on "its input box holds text" for good.
    pub fn with_harness(mut self, harness: Option<&str>) -> Self {
        self.harness = harness.map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned);
        self
    }

    /// The notice-and-stash box's windows (`seats.box_grace_s`, `seats.box_cap_s`): a box that runs with
    /// both zero never waits through the grace.
    pub fn with_box_windows(mut self, grace_s: f64, cap_s: f64) -> Self {
        self.box_grace_s = grace_s;
        self.box_cap_s = cap_s;
        self
    }

    /// The newest proven owner prompt in the pane's own transcript (epoch seconds) and the clock it is
    /// judged against: presence's half (a), gen3 `presence.py:117-122`.
    pub fn with_owner_prompt(mut self, owner_prompt_at: Option<f64>, now: f64) -> Self {
        self.owner_prompt_at = owner_prompt_at;
        self.now = now;
        self
    }

    /// Type `text` into `seat`'s pane `handle`, through the hold gate and the presence gate.
    ///
    /// `boxed` says whether the caller wants the notice-and-stash box (a fold's `/resume`, a wake): with
    /// it false, a person in the pane refuses the send rather than waiting through the box.
    pub fn type_into(&self, seat: &str, handle: &str, text: &str, boxed: bool, sleep: &mut dyn FnMut(f64)) -> Typed {
        let t = std::cell::Cell::new(self.now);
        let mut advance = |s: f64| { sleep(s); t.set(t.get() + s); };
        let mut clock_at = || t.get();
        let mut clock = BoxClock { sleep: &mut advance, now: &mut clock_at };
        self.type_into_core(seat, handle, text, boxed, None, &mut clock, None, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn type_into_bounded(&self, seat: &str, handle: &str, text: &str, cap_limit: Option<f64>, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>) -> Typed {
        self.type_into_core(seat, handle, text, true, cap_limit, clock, ready, true)
    }

    /// The `seats.blocking_prompts` answer path (12-13, fleet-seats-expert): a dialog's KEYS are bytes, not a line —
    /// `enter` is sent only when the row spells it, so `1` selects grok's allow-once without submitting a turn.
    ///
    /// A blocking modal dialog has no empty CLI composer on screen (Orca reads `DraftState::Missing`/`Null`; tmux's
    /// cursor sits on a menu row), so this path cannot require `gate_send`'s empty-composer proof: it gates on holds,
    /// owner presence (`owner_prompt_at` and settle stability), fails closed on an unreadable draft slot, and refuses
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
        if let Some(why) = attended(&mut read, self.owner_prompt_at, self.presence_prompt_s, self.settle_s, self.now, sleep) {
            return Some(Typed::Present(why));
        }
        match self.host.draft(handle) {
            Some(Err(err)) => Some(Typed::Refused(format!("the pane's input box could not be read ({err})"))),
            Some(Ok((text, DraftState::String))) if self.host.reads_composer() && !text.is_empty() => Some(Typed::Refused("its input box holds text".to_owned())),
            _ => None,
        }
    }

    /// A line the host refused. One refused at its CLI's own question is HELD, the answer every resident pass spends
    /// nothing on, so it is asked again once the question is gone; any other is refused, or a person's (`present`).
    fn unsent(why: String, present: bool) -> Typed {
        if why.contains(&format!("[{}]", crate::cliprompt::ASKING)) {
            Typed::Held { episode: episode_of(&why), why }
        } else if present { Typed::Present(why) } else { Typed::Refused(why) }
    }

    #[allow(clippy::too_many_arguments)]
    fn type_into_core(&self, seat: &str, handle: &str, text: &str, boxed: bool, cap_limit: Option<f64>, clock: &mut BoxClock<'_>, ready: Option<&mut dyn FnMut(f64) -> Result<(), String>>, refuse_box_err: bool) -> Typed {
        if let Hold::Held { why, episode } = hold_gate(self.holds, seat) { return Typed::Held { why, episode }; }
        let row = self.host.list(None).ok().and_then(|rows| rows.into_iter().find(|r| r.handle == handle));
        let shell = row.as_ref().is_some_and(|r| r.shell);
        let agent = row.and_then(|r| r.agent).filter(|a| !a.trim().is_empty()).or_else(|| if shell { None } else { self.harness.clone() });
        let mut read = || -> Draft { self.host.draft(handle).unwrap_or(Err(HostError::unreadable("no draft slot"))) };
        let now = (clock.now)();
        let person = if draft_counts(agent.as_deref()) { None } else { attended(&mut read, self.owner_prompt_at, self.presence_prompt_s, self.settle_s, now, clock.sleep) };
        match gate_send(&read(), agent.as_deref(), person) {
            Gate::Pass => self.host.send(handle, text, true).map(|()| Typed::Sent).unwrap_or_else(|e| Self::unsent(e.to_string(), false)),
            Gate::Refuse { why } => Typed::Refused(why),
            Gate::Box { why, .. } if !boxed => Typed::Present(why),
            Gate::Box { why, .. } => {
                let eff_cap = cap_limit.map_or(self.box_cap_s, |c| self.box_cap_s.min(c));
                match boxed_send_ready(self.host, handle, text, self.box_grace_s, eff_cap, &why, true, clock, ready) {
                    Ok(()) => Typed::Sent,
                    Err(s) if s == BOX_SENT => Typed::Sent,
                    Err(w) => Self::unsent(w, !refuse_box_err),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The Hosts cache (gen3 __init__.py:916-1102)
// ---------------------------------------------------------------------------------------------

/// A bounded, time-held view of one host's list and tails, so a walk over many seats asks the host
/// once. Ported from gen3 `Hosts` (`__init__.py:916-1102`): rows may be up to `seats.pane_list_ttl_s`
/// old; ONE list per host is in flight, and a second caller joins it; a lifecycle change `forget`s the
/// held list and tails.
///
/// This port keeps the cache arithmetic and the one-list-in-flight rule deterministic and synchronous
/// (the threading is the caller's, since `fleetd-seats` has no runtime of its own); the answer shape —
/// `(rows, error)` where `(None, Some)` is UNKNOWN and `(Some, None)` is a reading — matches gen3.
pub struct Hosts<H: PaneHost> {
    host: H,
    pane_list_ttl_s: f64,
    kept_max_s: f64,
    pane_tail_ttl_s: f64,
    tail_cache_entries: usize,
    held: Option<(f64, Vec<Pane>)>,
    tails: Vec<TailEntry>,
    epoch: u64,
}

struct TailEntry {
    handle: String,
    lines: usize,
    at: f64,
    text: String,
}

impl<H: PaneHost> Hosts<H> {
    /// Build the cache around `host`, reading its TTL and bound from settings.
    pub fn new(host: H, settings: &dyn Settings) -> Result<Self, HostError> {
        Ok(Self {
            host,
            pane_list_ttl_s: settings.number("seats.pane_list_ttl_s")?,
            kept_max_s: settings.number("seats.kept_max_s")?,
            pane_tail_ttl_s: settings.number("seats.pane_tail_ttl_s")?,
            tail_cache_entries: tail_cache_entries(settings)?,
            held: None,
            tails: Vec::new(),
            epoch: 0,
        })
    }

    /// The host under the cache.
    pub fn host(&self) -> &H {
        &self.host
    }

    /// The panes, held for `seats.pane_list_ttl_s`, else read now. `(rows, error)`: `Ok` is a reading,
    /// `Err` is UNKNOWN, never an empty list.
    pub fn panes(&mut self, now: f64) -> Result<Vec<Pane>, HostError> {
        self.held_or_read(now, self.pane_list_ttl_s)
    }

    /// The panes inside a kept walk (gen3 `Hosts.kept`, `__init__.py:1031`): a held list up to
    /// `seats.kept_max_s` old answers without a host call, so a walk over every seat asks a slow host
    /// once and reads the rest from one list. The next list runs behind the answer in gen3
    /// (`list_behind`); this port is synchronous (the threading is the caller's), so the caller reads
    /// again through [`Hosts::panes`] once the walk is out. Past `kept_max_s` the list is read now,
    /// exactly as gen3's "a reader past kept_max_s asks itself".
    pub fn panes_kept(&mut self, now: f64) -> Result<Vec<Pane>, HostError> {
        self.held_or_read(now, self.kept_max_s)
    }

    /// The held list while it is younger than `max_age_s`, else a list read now.
    fn held_or_read(&mut self, now: f64, max_age_s: f64) -> Result<Vec<Pane>, HostError> {
        match &self.held {
            Some((at, rows)) if now - at < max_age_s => Ok(rows.clone()),
            _ => self.read_panes(now),
        }
    }

    fn read_panes(&mut self, now: f64) -> Result<Vec<Pane>, HostError> {
        let epoch = self.epoch;
        let rows = self.host.list(None)?;
        let rows = dedupe_panes(rows)?;
        if epoch == self.epoch {
            self.held = Some((now, rows.clone()));
        }
        Ok(rows)
    }

    /// The agent the host names in pane `handle`, or `None`.
    pub fn agent(&mut self, handle: &str, now: f64) -> Result<Option<String>, HostError> {
        let rows = self.panes(now)?;
        Ok(rows
            .into_iter()
            .find(|row| row.handle == handle)
            .and_then(|row| row.agent))
    }

    /// The pane's last `lines` lines, held for `seats.pane_tail_ttl_s`; `fresh` reads now.
    pub fn tail(&mut self, handle: &str, lines: usize, now: f64, fresh: bool) -> Result<String, HostError> {
        if !fresh {
            if let Some(entry) = self
                .tails
                .iter()
                .find(|entry| entry.handle == handle && entry.lines == lines)
            {
                if now - entry.at < self.pane_tail_ttl_s {
                    let text = entry.text.clone();
                    // A HIT is a use: move it to the recent end.
                    self.tails.retain(|e| !(e.handle == handle && e.lines == lines));
                    self.tails.push(TailEntry {
                        handle: handle.to_owned(),
                        lines,
                        at: now,
                        text: text.clone(),
                    });
                    return Ok(text);
                }
                self.tails.retain(|e| !(e.handle == handle && e.lines == lines));
            }
        }
        let epoch = self.epoch;
        let text = self.host.tail(handle, lines)?;
        if epoch == self.epoch {
            self.tails.push(TailEntry {
                handle: handle.to_owned(),
                lines,
                at: now,
                text: text.clone(),
            });
            while self.tails.len() > self.tail_cache_entries {
                self.tails.remove(0);
            }
        }
        Ok(text)
    }

    /// Invalidate the held list and every tail after a pane lifecycle change (gen3 `forget`,
    /// `__init__.py:1092-1102`): a list that began before the change is not held, and a stale tail is
    /// never served.
    pub fn forget(&mut self) {
        self.held = None;
        self.tails.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }
}

/// `seats.pane_tail_cache_entries`, bounded: an unreadable, negative or absurd value answers the
/// default, because a bound that fails open is not a bound (gen3 `tail_cache_entries`,
/// `__init__.py:170-177`).
pub fn tail_cache_entries(settings: &dyn Settings) -> Result<usize, HostError> {
    const DEFAULT: usize = 512;
    const MAX: usize = 1_000_000;
    match settings.count("seats.pane_tail_cache_entries") {
        Ok(n) if (0..=MAX as i64).contains(&n) => Ok(n as usize),
        _ => Ok(DEFAULT),
    }
}

/// Refuse a host list that names a handle twice: a duplicate handle makes every per-handle answer a
/// guess (gen3 `orca.py:544` and `tmux.py:255` both refuse one).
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

// ---------------------------------------------------------------------------------------------
// Orphan reattach (gen3 hosts.pane_of / orphan_of, __init__.py:418-440)
// ---------------------------------------------------------------------------------------------

/// What to do with each orphaned pane a fresh list named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanPlan {
    /// Orphans to reattach (their saved tab is gone).
    pub reattach: Vec<String>,
    /// Orphans already parked (their saved tab stands): alive, never reattached.
    pub parked: Vec<String>,
}

/// Plan the orphans a host listed: each is either reattached or named as parked, never silently
/// dropped (the lane brief's `an_orphaned_pane_is_reattached_or_named_not_silently_dropped`).
///
/// A row's `orphaned` and `parked` are exclusive by the host's own projection
/// (gen3 `orca.py:512-516`); a row that is both, or neither while `orphaned`, is unreadable, because a
/// plan that guesses would reattach a mounted pane or drop a lost one.
pub fn plan_orphans(rows: &[Pane]) -> Result<OrphanPlan, HostError> {
    let mut plan = OrphanPlan {
        reattach: Vec::new(),
        parked: Vec::new(),
    };
    for row in rows {
        if row.orphaned && row.parked {
            return Err(HostError::Unreadable(format!(
                "pane {} is both orphaned and parked",
                row.handle
            )));
        }
        if row.parked {
            plan.parked.push(row.handle.clone());
        } else if row.orphaned {
            plan.reattach.push(row.handle.clone());
        }
    }
    Ok(plan)
}

/// Reattach every orphan the host listed, naming each one it could not; returns the handles reattached
/// and the `(handle, why)` of those it could not. A parked orphan is left mounted (never reattached).
///
/// gen3 `Orca.reattach` (`orca.py:853-856`) with the CALLER's setting `seats.reattach_orphans` gating it:
/// the host's own list is a display projection, and a parked pane is the seat's live pane. After a
/// reattach the screen ends on the seat `seats.reattach_end_seat` names (else `seats.integrator_seat`),
/// gen3 `verbs.py` `_end_focus` (3823-3849), unless `seats.reattach_end_focus` is "off".
pub fn reattach_orphans(
    host: &dyn PaneHost,
    settings: &dyn Settings,
    timeout: Option<f64>,
) -> Result<ReattachOutcome, HostError> {
    let rows = host.list(timeout)?;
    let plan = plan_orphans(&rows)?;
    let mut done = Vec::new();
    let mut failed = Vec::new();
    if !settings.flag("seats.reattach_orphans")? {
        // The setting is off: the orphans are named, not reattached, and not dropped.
        for handle in plan.reattach {
            failed.push((handle, "seats.reattach_orphans is off".to_owned()));
        }
        return Ok((done, failed));
    }
    if !plan.reattach.is_empty() {
        // gen3 reads `seats.reattach_end_focus` on this very path before the first switch (`_front_pane`,
        // verbs.py:3815) and again in `_end_focus` (verbs.py:3828): "restore" ends on the pane in front
        // before the switches, "lead" ends on `seats.reattach_end_seat`'s pane, "off" leaves the screen
        // where the last `terminal switch` put it. This port's `PaneHost` has no focus slot — gen3's own
        // `not callable(focus)` guard leaves the screen too — so the answer is the same whatever the
        // mode; the read stays so the pass is decided on the setting the catalog ships, and an
        // unreadable value is an error, never a literal.
        // gen3's `setting()` answers the CATALOG's default when no layer names the key, so an absent key is
        // "restore", never an unreadable error: this read shares the path with callers whose settings carry no
        // entry for it (the reattach bound's own fixtures among them), and gen3 would not refuse them.
        const END_FOCUS_DEFAULT: &str = "restore";
        let end_focus = settings.text("seats.reattach_end_focus").unwrap_or_else(|_| END_FOCUS_DEFAULT.to_owned());
        if !matches!(end_focus.as_str(), "restore" | "lead" | "off") {
            return Err(HostError::unreadable(format!(
                "setting seats.reattach_end_focus is not a choice (got {end_focus:?})"
            )));
        }
    }

    // gen3 `seatwake.py:306` `_bound_readopts`: `seats.reattach_orphans_per_hour` (shipped default 1) bounds how many
    // times in any hour the live-set look re-adopts one seat's orphan terminal — each re-adopt switches the owner's
    // screen through the orphan's tab before the rebind restores it — and a seat past the bound is left orphaned until
    // the hour clears. The bound applies to this look's re-adoptions: the cap'th-orphan-past is named, never switched
    // to. An unread setting falls to the shipped default, as gen3's `setting` falls to the catalog default.
    let cap = settings.count("seats.reattach_orphans_per_hour").unwrap_or(1);
    for (i, handle) in plan.reattach.into_iter().enumerate() {
        if i as i64 >= cap {
            failed.push((handle, format!(
                "orphaned again after {cap} re-adopt(s) this hour (seats.reattach_orphans_per_hour); \
                 left orphaned until the hour clears: the pane host keeps dropping its tab"
            )));
            continue;
        }
        match host.reattach(&handle) {
            Ok(()) => done.push(handle),
            Err(err) => failed.push((handle, err.to_string())),
        }
    }
    if !done.is_empty() {
        // gen3 `verbs.py` `_end_focus` (3823-3849): each reattach's `terminal switch` focuses the tab it puts
        // back, so the screen ends on whichever orphan sorted last (owner 11-15). The screen ends on the
        // seat the settings name instead: `seats.reattach_end_seat`, else `seats.integrator_seat` (the
        // estate's lead), unless `seats.reattach_end_focus` is "off". A seat with no live pane on this
        // host is never guessed past: the screen stays where the reattach left it.
        let mode = settings.text("seats.reattach_end_focus").unwrap_or_default();
        if mode != "off" {
            let seat = settings.text("seats.reattach_end_seat").unwrap_or_default().trim().to_owned();
            let seat = if seat.is_empty() {
                settings.text("seats.integrator_seat").unwrap_or_default().trim().to_owned()
            } else {
                seat
            };
            if !seat.is_empty() {
                // The list is read again: the reattach issued new handles (gen3 verbs.py:3808). The seat's
                // live pane is the pane whose title or tab title is the seat's, as `gather.rs` `bind_pane`
                // names it; gen3 reads it from the seat's register record and proves it live (verbs.py:3838-3841).
                let rows = host.list(timeout).unwrap_or_default();
                if let Some(target) = rows.iter().find(|p| {
                    p.live() && (p.title.as_deref() == Some(seat.as_str()) || p.tab_title.as_deref() == Some(seat.as_str()))
                }) {
                    // gen3 `named.focus(target)`: the host's switch is this crate's focus — a switch on the
                    // pane focuses its tab and leaves its process running untouched. A refusal leaves the
                    // screen where the reattach left it (gen3 verbs.py:3846-3847 answers the refusal as a line,
                    // and this port has no line channel, so the switch's error is not carried).
                    let _ = host.reattach(&target.handle);
                }
            }
        }
    }
    Ok((done, failed))
}

// ---------------------------------------------------------------------------------------------
// The module-level CLI slots (gen3 __init__.py:82-109; rungs read these, never a host's name)
// ---------------------------------------------------------------------------------------------

/// What each adapter declares so a hook rung can read a pane send without naming a host. Each adapter
/// contributes its own entries; [`grammars`] and the rest merge them (gen3 `programs`/`sends`/...).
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

/// The slots every registered adapter declares, merged (gen3 `programs`/`sends`/`targets`/`texts`/
/// `submits`, `__init__.py:515-553`).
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

// ---------------------------------------------------------------------------------------------
// The one CLI seam every adapter shares (gen3 `__init__.py:404-415` `failed`, `subprocess.run`)
// ---------------------------------------------------------------------------------------------

// The primitives below are the project's ONE primitive layer for a pane host's CLI: a bounded child
// process, its exit status as one line, and POSIX quoting. They live here rather than inside `orca`
// because the tmux adapter runs a CLI too, and a second runner is refused at review.

/// The exit status of a call as one line: a signal by name, else `rc N - <last own line>`, else
/// `probe failed (rc N)` (gen3 `failed`, `__init__.py:404-415`).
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

/// The stderr as the reason a reader sees, or stdout when stderr is blank (gen3 `stderr or stdout`,
/// `orca.py:337`).
pub(crate) fn stderr_or<'a>(stdout: &'a str, stderr: &'a str) -> String {
    if stderr.trim().is_empty() {
        stdout.to_owned()
    } else {
        stderr.to_owned()
    }
}

/// POSIX single-quote a word, as `shlex.quote` does (gen3 `shlex.quote`, `orca.py:674`).
pub(crate) fn shlex_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\"'\"'"))
}

/// The process's monotonic-ish wall clock in seconds (system time since the epoch). The verbs use it
/// only for relative ages and the retirement deadline; a clock skew changes those, never a decision
/// about what the host said.
pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

const MAX_HOST_DURATION_S: f64 = 86_400.0 * 365.0;

fn safe_duration_secs(s: f64, min_s: f64) -> std::time::Duration {
    if !s.is_finite() || s <= min_s {
        fleetd_infra::time::safe_duration_secs(min_s)
    } else {
        fleetd_infra::time::safe_duration_secs(s.min(MAX_HOST_DURATION_S))
    }
}

/// Sleep a short backoff between retirement re-reads (gen3 `time.sleep(min(0.05, ...))`,
/// `orca.py:850`; the tmux respawn proof uses the same bound, `tmux.py:445`).
pub(crate) fn sleep_short(s: f64) {
    if s.is_finite() && s > 0.0 {
        std::thread::sleep(safe_duration_secs(s, 0.0));
    }
}

/// Run `cmd` to completion within `cap` seconds, killing it on timeout, and return its captured
/// output. A timeout, a missing program or an I/O failure is `Err(why)` — the FAIL-CLOSED seam: a call
/// that did not answer is never an empty success (gen3 `subprocess.run(..., timeout=timeout)`,
/// `orca.py:323-326`).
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

/// An SSH host alias, never options or shell text (gen3 `alias_argv`, `fabd/transport.py:282-283`).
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

/// THE NODE DOOR: one command run on `node` through its SSH host alias and its normal known_hosts, never a gateway
/// identity, a forwarded key or a host-key override (gen3 `transport.alias_argv`, `fabd/transport.py:276-286`): an alias,
/// not options or shell text, and the remote login shell reads ONE quoted string. A node's tmux pane host
/// ([`tmux::Tmux`]) and a node seat's relaunch (crate::duty's noderelaunch, gen3 `nodecensus.Reader.relaunch`) both
/// reach a node through it. `allow_empty` admits an empty word (tmux's `capture-pane` start flag); a NUL never passes.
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

/// [`alias_argv`]'s command run once, with no stdin, killed with its group past `cap` seconds, its stderr never kept (a
/// peer can fail noisily and print diagnostic credentials) and its stdout read to at most `limit` bytes; one more fails
/// the read itself (gen3 `transport.alias_command`, `fabd/transport.py:331-346`) -> (exit code, stdout).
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

/// The Orca adapter (gen3 `fleetd/seats/hosts/orca.py`): its CLI, read with `--json`, and a placement
/// order from `seats.orca_place_order`.
pub mod orca {
    use super::*;
    use crate::clock::{self, SharedClock};

    mod samepane;

    /// The CLI effect seam. Injected runners receive the same argv, cwd and timeout as the CLI;
    /// runtime-backed CLI shortcuts are disabled so a fixture call cannot escape to a live socket.
    /// `seats.orca_retry_wait_submit_s`'s shipped value, used when the knob does not read.
    const RETRY_WAIT_SUBMIT_S_DEFAULT: f64 = 5.0;
    /// `seats.orca_wait_submit_s`'s shipped value, used when the knob does not read.
    const WAIT_SUBMIT_S_DEFAULT: u64 = 3;

    pub trait Runner: Send + Sync {
        fn run(&self, exe: &str, args: &[&str], cwd: Option<&str>, cap: f64) -> Result<std::process::Output, String>;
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

    /// The Orca adapter. Programme path, timeouts and the placement order all come from settings.
    ///
    /// The project's pane folder is NOT read here: gen3 derives it from the seat record
    /// (`identity.pane_folder`, `fleetd/seats/identity.py:163-168`) into `Start.folder`, so the adapter
    /// reads the caller's answer and never a second copy of `seats.pane_project_folders`.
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
        /// `seats.pane_tail_ttl_s`: how old a held screen [`PaneHost::tail_held`] may answer from (0 reads every time).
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
        /// Build the adapter from settings (gen3 `Orca.__init__`/`_exe`/`_runtime`, `orca.py:446-459`).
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
                pty_start_slack_s: settings.number("seats.orca_pty_start_slack_s")?,
                daemon_log_read_bytes: match settings.count("seats.orca_daemon_log_read_bytes")? {
                    bytes if bytes > 0 => bytes as u64,
                    bytes => {
                        return Err(HostError::unreadable(format!(
                            "setting seats.orca_daemon_log_read_bytes is {bytes}; a look reads at least one byte"
                        )))
                    }
                },
                // A settings layer that cannot name the key (a stub) holds the shipped default; zero is refused.
                leaders_max: match settings.count("seats.orca_leaders_max") {
                    Ok(n) if n > 0 => n as usize,
                    Ok(n) => {
                        return Err(HostError::unreadable(format!(
                            "setting seats.orca_leaders_max is {n}; the leader map holds at least one pty"
                        )))
                    }
                    Err(_) => leaders::LEADERS_MAX_DEFAULT,
                },
                suggestion_hints: suggestion_hints(settings),
                proc_root: std::path::PathBuf::from(crate::sessions::DEFAULT_PROC_ROOT),
                clock: clock::system(),
                mounts: std::sync::Mutex::new(BTreeMap::new()),
                landings: std::sync::Mutex::new(BTreeMap::new()),
                same_pane: samepane::SamePane::read(settings),
                // An unreadable TTL holds nothing (every look reads now), never a screen held forever.
                pane_tail_ttl_s: settings.number("seats.pane_tail_ttl_s").map_or(0.0, |s| s.max(0.0)),
                screen_entries: super::tail_cache_entries(settings)?,
                spawn_alarm_per_min: match settings.count("seats.orca_cli_spawn_alarm_per_min") {
                    Ok(n) if n >= 0 => n as u64,
                    _ => SPAWN_ALARM_PER_MIN_DEFAULT,
                },
                // An unread knob keeps the shipped wait (as the spawn alarm does): the reissue is Orca's own named form, so a
                // missing knob must never refuse every Orca verb.
                retry_wait_submit_s: settings.number("seats.orca_retry_wait_submit_s").map_or(RETRY_WAIT_SUBMIT_S_DEFAULT, |s| s.max(0.0)),
                wait_submit_s: settings.count("seats.orca_wait_submit_s").map_or(WAIT_SUBMIT_S_DEFAULT, |n| n.clamp(0, 60) as u64),
                // Every real layer resolves the catalog's shipped `true` (a duty reads the same catalog); a stub
                // that cannot name the key keeps the CLI fallback it was written against.
                request_spawn_guard: settings.flag("fleetd.request_spawn").unwrap_or(false),
                runner,
            })
        }

        /// The same adapter reading quiet times against `clock` instead of the process clock.
        pub fn with_clock(mut self, clock: SharedClock) -> Self {
            self.clock = clock;
            self
        }

        /// Orca's daemon log (`<seats.orca_user_data>/logs/daemon.log`), whose `session-created` lines name each
        /// pty's leader ([`leaders`]). None when no user-data dir is configured: an empty setting is UNKNOWN, never a
        /// path joined onto nothing (12-08: `logs/daemon.log` against the process's cwd).
        pub fn daemon_log(&self) -> Option<std::path::PathBuf> {
            self.user_data_root().map(|root| leaders::daemon_log(&root))
        }

        /// The configured user-data dir, home-expanded; None when the setting is empty.
        fn user_data_root(&self) -> Option<String> {
            Some(self.user_data.trim()).filter(|s| !s.is_empty()).map(expand_home)
        }

        /// The configured launcher path (not resolved here; `present()` resolves against PATH).
        pub fn exe(&self) -> &str {
            &self.exe
        }

        /// The pane folder the `folder` rung files under (`seats.orca_pane_folder`).
        pub fn pane_folder(&self) -> &str {
            &self.pane_folder
        }

        /// The placement order this adapter reads NOW (`seats.orca_place_order` captured at build).
        pub fn order(&self) -> &[String] {
            &self.place_order
        }

        /// Orca's user-data dir (`seats.orca_user_data`), under which its runtime metadata lives.
        pub fn user_data(&self) -> &str {
            &self.user_data
        }

        /// The runtime metadata path (`<user data>/orca-runtime.json`, gen3 `_orca_runtime.metadata_path`,
        /// `_orca_runtime.py:63-64`). None when no user-data dir is configured (never `/orca-runtime.json`).
        pub fn runtime_path(&self) -> Option<std::path::PathBuf> {
            self.user_data_root().map(|root| std::path::Path::new(root.trim_end_matches('/')).join("orca-runtime.json"))
        }

        /// The metadata a socket call goes through: the configured one, else the one Orca's own CLI reads
        /// ([`cli_runtime_path`]), so a read goes to the very runtime the CLI would have asked.
        fn metadata_path(&self) -> std::path::PathBuf {
            self.runtime_path().unwrap_or_else(cli_runtime_path)
        }

        /// The cap a call runs under: `seats.host_timeout_s`, or `timeout` clamped into it (gen3 `_call`,
        /// `orca.py:461-464`). `None` is the full configured cap, never an unbounded wait.
        fn cap(&self, timeout: Option<f64>) -> f64 {
            match timeout {
                None => self.host_timeout_s,
                Some(t) => t.max(0.0).min(self.host_timeout_s),
            }
        }

        /// [`Orca::cap`] for a test that pins the timeout guard's value (the NAMED UNBOUNDED tooth).
        pub fn cap_for_test(&self, timeout: Option<f64>) -> f64 {
            self.cap(timeout)
        }

        /// The running Orca's runtime metadata when a call may go over its socket: this machine's own Orca (no remote
        /// env points the CLI elsewhere) whose metadata stands (gen3 `_runtime_call`'s gate, `orca.py:239`).
        ///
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

        /// The raw `terminal list --include-visual-layouts` reply, exactly as the host sent it, for a
        /// caller that needs a vendor field this crate does not model (the ROUND TRIP tooth; the pane
        /// projection keeps only the fields [`Pane`] declares).
        pub fn raw_list_reply(
            &self,
            timeout: Option<f64>,
        ) -> Result<serde_json::Value, HostError> {
            self.call(&["terminal", "list", "--include-visual-layouts"], timeout)
        }

        /// One Orca call: over the running Orca's runtime socket where it carries the verb the same way
        /// ([`runtime_request`], [`over_socket`]: a named pane's read, send, close and switch, and a list), else over
        /// its CLI (`--json`), unless `fleetd.request_spawn` refuses the process ([`spawn_guarded`]): the reply's
        /// `result` object, or the reason it did not read. The CLI is ported from gen3 `run` (`orca.py:304-342`):
        ///
        /// - the CLI is spawned once with `args + ["--json"]` (gen3 `subprocess.run`, `:324`);
        /// - a launch failure or a timeout is `Unreadable`, never an empty success (`:325-326`);
        /// - a reply `{"ok": false}` / `{"error": ...}` is the host's own `Refused`, carrying its
        ///   `code` (`:331-335`);
        /// - a non-zero exit is `Unreadable` (`:336-338`); so is stdout that is not JSON (`:339-340`);
        /// - otherwise `result` if it is an object, else `{}` (`:341-342`).
        ///
        /// EXIT CODE AND STDERR. gen3 keeps the CLI's own last line as the reason (`failed`, `:337`); the
        /// port keeps the exit code and the last non-empty stderr/stdout line, clipped. The config env
        /// is passed through untouched.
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
            if self.runner.is_none() { note_spawn(&label, self.spawn_alarm_per_min); }
            let mut argv = args.to_vec();
            argv.push("--json");
            let runner: &dyn Runner = self.runner.as_deref().unwrap_or(&CliRunner);
            let output = runner.run(&self.exe, &argv, cwd, self.cap(timeout)).map_err(|why| HostError::unreadable(format!("{label}: {why}")))?;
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

        /// One `terminal read --screen` reply, read through the vendor's own field names (gen3 `draft`,
        /// `orca.py:754-777`). Returns `(draft text, state)` where a failed CLI call is the state's own
        /// `Unreadable`: a box the host would not read is NEVER a value claiming the box is empty.
        ///
        /// THE DRAFT FIELD. `terminal.draft` is read retaining an explicit null/empty (gen3 `_walk`
        /// `nullable`/`allow_empty`, `:764`). When it is absent and the reply says `source == "screen"`,
        /// the framed box on the rendered screen answers (`screen_draft`, `__init__.py:373-396`), and a
        /// screen that frames none stays `Missing`. An empty string with no rendered screen is `Unknown`
        /// (it cannot authorize a send, `:775-776`).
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

        /// `account list`: over the running Orca's runtime socket when one answers here (`accounts.list`, gen3
        /// `_orca_runtime.list_accounts`), else the CLI; `--no-refresh-stale` is a runtime-only flag, so a held-state read
        /// with no runtime socket is a refusal (gen3 orca.py `_runtime_call`, `run`'s `_RUNTIME_ONLY_FLAGS`).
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

        /// Every Claude account this host manages (gen3 orca.py `accounts`: `account list` as its CLI asks it), the
        /// candidates duty 10's account switch picks from.
        pub fn claude_accounts(&self) -> Result<Vec<super::ratelimits::ClaudeAccount>, HostError> {
            self.account_list(None, true).map(|reply| super::ratelimits::claude_accounts(&reply))
        }

        /// One `terminal send` and its reply (gen3 `Orca.send`, `orca.py:779-780`: `terminal send --terminal <h> --text <t>
        /// [--enter]`), carrying `--wait-submit <wait>` when a receipt is asked ([`PaneHost::send_submit`]).
        fn send_reply(&self, handle: &str, text: &str, enter: bool, wait: Option<&str>) -> Result<serde_json::Value, HostError> {
            let mut args = vec!["terminal", "send", "--terminal", handle, "--text", text];
            if enter {
                args.push("--enter");
            }
            if let Some(wait) = wait {
                args.extend(["--wait-submit", wait]);
            }
            // ORCA NAMES ITS OWN RETRY (12-09 20:16Z: a live pane's wake answered `terminal_handle_stale` "Terminal prompt
            // request ID: <id>. Re-issue the exact command with --retry-request <id> --wait-submit <seconds>; do not retry it
            // without that ID", and the beacon wake read the live seat unreachable). After an ambiguous transport failure the
            // same command is reissued ONCE in that form; Orca replays the request's own result and never types it twice.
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
            if !ready {
                if switch_guard != "warn" { return Err(HostError::coded(format!("orca account select refused before the switch: {why}"), "running_sessions_not_kept")); }
                if let Some(cb) = on_exposure { cb(&why); }
            }
            runtime_call(&self.metadata_path(), "accounts.selectClaude", Some(select_claude_params(account_id)), self.host_timeout_s)
        }
    }

    /// Orca's Claude account stores and the config dir inside each entry (gen3 orca.py `ACCOUNT_LAYOUTS`).
    pub const ACCOUNT_LAYOUTS: [(&str, &str); 2] = [("claude-profiles", "home"), ("claude-accounts", "auth")];
    pub const SWITCH_SETTING: &str = "claudeAccountSwitchRunningSessions";
    pub const SWITCH_KEEPS: &str = "keep";
    pub const PROFILE_INDEX: &str = "orca-profile-index.json";
    pub const PROFILE_STORE: &str = "profile-state.db";
    const REMOTE_ENV: [&str; 2] = ["ORCA_ENVIRONMENT", "ORCA_PAIRING_CODE"];
    /// The code of a call `fleetd.request_spawn` kept from starting the CLI.
    pub const REQUEST_SPAWN_REFUSED: &str = "request_spawn_refused";
    /// The verbs the CLI still carries alone, which `fleetd.request_spawn` never refuses: a send (its prompt delivery and
    /// surface proof), a create, a close, a switch, the two titles, and the account verbs (`account list` refreshing
    /// stale usage with no runtime here; `account select` is the autoswitch door). a6cd0db49 moves sends onto the runtime
    /// socket (held until after the 12-08 freeze; seats-expert d9736c2e); account select has no socket path yet. A verb
    /// leaves this list only when its socket path has landed and its CLI fallback is to be refused too.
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

    /// The runtime metadata Orca's CLI reads when nothing names its user-data dir (gen3 `default_runtime`, `data_roots`,
    /// orca.py:384-393): `ORCA_USER_DATA_PATH`, else `$XDG_CONFIG_HOME/orca`, else `~/.config/orca`.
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

    /// The runtime method and params a CLI verb maps to, for the verbs the runtime socket answers exactly as the CLI does
    /// (gen3 `_RUNTIME_FLAGS`, `_orca_runtime.read`, `send`, `list_terminals`, `close_terminal` and `focus_terminal`): a
    /// named pane's `terminal read [--screen]`, `terminal send [--text T] [--enter]`, `terminal close` and `terminal switch`,
    /// and `terminal list [--include-visual-layouts]`. Any other verb or flag stays the CLI's (`None`).
    ///
    /// A send is built as the CLI's `terminal send` handler builds it (gen3 `_orca_runtime.send`): text with Enter is an
    /// agent prompt, anything else plain input, and the CLI names itself as the client. The prompt-delivery id and the
    /// parked surface depend on the runtime and are added by [`over_socket`].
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

    /// The process's screen cache: each pane's last `terminal read --screen` reply with the clock it was read at, keyed by
    /// the Orca it came from and the pane's handle. An Orca's epoch moves on every write into one of its panes, so a read in
    /// flight across a write is never held. 12-08 13:48Z: every tick built its own adapter, the front read one Devin pane three times in
    /// 10 s, and each read cost an Electron boot (about 200 % CPU) and a renderer serialize of the pane the owner types in.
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

    fn epoch_now() -> f64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
    }

    /// Count one CLI spawn; past `bar` spawns in the last minute, say so on stderr (the front's journal) at most once a
    /// minute, naming the verb that crossed it.
    fn note_spawn(label: &str, bar: u64) {
        CLI_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        note_verb(label, true);
        let now = epoch_now();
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
        let now = epoch_now();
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

/// The capability the runtime names when a prompt send carries a durable request id (gen3 `_orca_runtime.PROMPT_DELIVERY`).
    pub const PROMPT_DELIVERY: &str = "terminal.prompt-delivery.v1";
    /// The capability the runtime names when `terminal.send` re-proves an `expectedSurface` at write time (gen3
    /// `_orca_runtime.EXPECTED_SURFACE`). A host without it strips the param, so no send asks it of such a host.
    pub const EXPECTED_SURFACE: &str = "terminal.expected-surface.v1";

    /// A runtime request that did not answer, and whether it left this process (`sent`): a write that never left typed
    /// nothing, so the CLI may make it; one that left may have landed, so it is never made again (gen3 `Refused.sent`).
    /// `refused` is Orca's own no: the request was answered, and not done.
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
        /// Read the metadata at `path`. The token goes only to a socket whose folder is this user's and no other user can
        /// write, so it never reaches a planted listener (gen3 `Runtime._metadata`).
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
            use std::io::{BufRead, BufReader, Write};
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
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).map_err(|e| sent(HostError::coded(format!("{method}: timeout: {e}"), "runtime_timeout")))?;
                if n == 0 { return Err(sent(HostError::coded(format!("{method}: runtime closed before replying"), "runtime_unavailable"))); }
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

    /// Each runtime's capability names, asked once per runtime id (gen3 `Runtime.capabilities`).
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

    /// The `expectedSurface` a send into a provably parked pane carries (gen3 `_parked_surface`, task/13042): the recorded
    /// pane key and parked standing a fresh strict list just proved, which the host re-proves inside the write, so a pane
    /// that remounted between this read and the bytes refuses instead of taking raw input. `None` when the pane is not
    /// proven parked or its row is not unique.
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

    /// One verb over the runtime socket, as gen3 `_runtime_call` asks it: the reply, a refusal, or `None` when the CLI asks
    /// instead. The CLI asks when no runtime answers here: for a read or a list on any `runtime_unavailable`; for a write
    /// (send, close, switch) only when the request never left this process, so a send is never typed twice; or when an older
    /// host answered a screen read with the stream (gen3 `_orca_runtime.read`).
    ///
    /// A send is gen3 `_orca_runtime.send` with `_parked_surface`: the runtime's capabilities (asked once a runtime), the
    /// `expectedSurface` a fresh strict list proves for a parked pane where the host can re-prove it, a durable
    /// `orchestrationRequestId` on an agent prompt where it offers prompt delivery; and it is delivered only when the runtime
    /// answers `send.accepted: true`, else `input_not_accepted`. A close whose PTY still runs refuses with the CLI's code.
    /// What the runtime socket made of one call: its answer (a reply or a refusal the CLI must not repeat), a screen read an
    /// older host answered with its stream only (the CLI asks it the way it understands), or no runtime answering here,
    /// and why (the CLI may carry it: nothing was typed).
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

    /// The reply a write must carry to count as done (gen3 `_orca_runtime.send` and `close_terminal`).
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
            Some(self.account_list(timeout, refresh).map(super::ratelimits::with_logins))
        }

        fn kept_copies(&self, user_home: &std::path::Path) -> Vec<std::path::PathBuf> {
            // gen3 `kept_copies` (orca.py:1166-1179): each layout store's entries, `~` the user home. An unset store names
            // none (never this process's working folder).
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
            // An absent launcher is a not-present host, never a refusal at call time (gen3 `present`,
            // `orca.py:466-471`).
            which(&self.exe).is_some()
        }

        fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            // gen3 `Orca.list` (`orca.py:473-526`): `terminal list --include-visual-layouts`, then each
            // row projected. A reply with no `terminals` array is UNKNOWN, never an empty list.
            let reply = self.call(&["terminal", "list", "--include-visual-layouts"], timeout)?;
            self.panes_in(&reply)
        }

        fn start(&self, start: &Start) -> Result<String, HostError> {
            // In the pane the seat had when that is there and free ([`samepane`]), else in a new tab as gen3
            // `Orca.start` made every one (`orca.py:668-685`): prove the handle, then title and mount.
            let (made, in_place) = match self.start_in_place(start) {
                samepane::InPlace::Started(made) => (made, true),
                samepane::InPlace::NewTab => (self.create(start)?, false),
                samepane::InPlace::Failed(err) => return Err(err),
            };
            let handle = need_str(&made, "terminal create", &["terminal.handle"])?;
            // The create's --title is the pane's automatic title, which the CLI in it retitles at once
            // (`orca.py:677-683`): set the custom pane and tab titles, and a refusal here never fails a
            // start that already made the pane.
            let _ = self.title(&handle, &start.title);
            let (state, listed) = self.mount(&handle);
            if let Ok(mut map) = self.mounts.lock() { map.insert(handle.clone(), state); }
            let pane_key = listed.or_else(|| samepane::made_key(&made));
            // Back in its old tab only when Orca names that very pane.
            let said = start.had.as_ref().filter(|had| in_place && pane_key.as_deref() == Some(had.key.as_str()))
                .map(|had| format!("it came back in its old tab{}", self.close_left_behind(&had.titles, &had.key)));
            if let Ok(mut map) = self.landings.lock() { map.insert(handle.clone(), Landed { pane_key, said }); }
            Ok(handle)
        }

        fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            // gen3 `Orca.tail` (`orca.py:716-718`): `terminal read --screen`, the last `lines` of `tail`, read now.
            Ok(screen_tail(&self.screen(handle, 0.0)?, lines))
        }

        fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            Ok(screen_tail(&self.screen(handle, self.pane_tail_ttl_s)?, lines))
        }

        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            self.send_reply(handle, text, enter, None).map(|_| ())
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
            // gen3 `Orca.stop` (`orca.py:805-806`): `terminal close --terminal <h>`.
            self.call(&["terminal", "close", "--terminal", handle], None).map(|_| ())
        }

        fn stop_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, HostError> {
            self.stopped_in_place(handle, within_s).or_else(|why| self.stop(handle).map(|()| Stopped::Closed(why)))
        }

        fn close_dead_tabs(&self, titles: &[String], used: &str) -> String {
            self.close_left_behind(titles, used)
        }

        fn draft(&self, handle: &str) -> Option<Draft> {
            // gen3 `Orca.draft` (`orca.py:754-777`). An unreadable reply is `Err`, never a value that
            // claims the box is empty: the send gate reads the distinction (`recut.py:65-78`).
            Some(self.read_draft(handle))
        }

        fn reads_composer(&self) -> bool {
            // gen3 `Orca.reads_composer = True` (`orca.py:443-444`): its draft is the composer field, not a screen row.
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
            // gen3 `Orca.send_fold_input` (`orca.py:786-805`): the pane still connected under the same terminal leader,
            // the composer field still reading `expected`, then the send. enter=false is the draft-stash keystroke: this
            // adapter proves no native stash custody, so it refuses it by name rather than guess at a Ctrl+S.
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
            // gen3 `Orca.reattach` (`orca.py:853-856`): `terminal switch --terminal <h>` puts an orphaned
            // terminal back in a tab; its pty and process run on untouched.
            self.call(&["terminal", "switch", "--terminal", handle], None).map(|_| ())
        }

        fn title(&self, handle: &str, label: &str) -> Result<(), HostError> {
            // gen3 `Orca.title` (`orca.py:808-819`): set the pane title (a stale handle is fine to refuse)
            // then the tab title, which the owner reads and which must not be refused.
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
            // gen3 `Orca.replace` (`orca.py:821-851`): prove the old pane's absence after close, then
            // start; ZERO starts before retirement proof. This port keeps that order: read the list,
            // end the captured handle if it is still listed, read again, and refuse if it persists. Its tab
            // stands where Orca can keep it, and the start goes back into it.
            let before = self.list(None)?;
            let prior = before.iter().find(|row| row.handle == handle && row.live()).cloned();
            let mut start = start.clone();
            if let Some(prior) = prior {
                start.had = start.had.or_else(|| prior.pane_key.clone().map(|key| HadPane { key, ..HadPane::default() }));
                let wait_s = start_wait_cap(self.host_timeout_s);
                let deadline = now_secs() + wait_s.max(0.0);
                self.stop_in_place(&prior.handle, wait_s)?;
                loop {
                    let fresh = self.list(None)?;
                    let still = fresh.iter().any(|row| row.handle == prior.handle && row.live());
                    if !still {
                        break;
                    }
                    if now_secs() >= deadline {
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
            // gen3 `Orca.worktree_inventory` (`orca.py:528-550`): fresh custody, every row, each binding
            // resolved by `placed`. A reply with no complete array is UNKNOWN, never empty.
            let reply = self.call(&["terminal", "list"], None)?;
            let terminals = reply
                .get("terminals")
                .and_then(|v| v.as_array())
                .ok_or_else(|| HostError::unreadable("terminal list has no complete terminal array"))?;
            inventory(terminals)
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
        /// Put a pane created with no tab into one, so a start never leaves the owner a seat he cannot see
        /// (gen3 `_mount`, `orca.py:687-700`). Best effort: a reattach failure is swallowed; the caller
        /// never fails a start that already made the pane.
        ///
        /// Answers the tab's state and the pane's lasting key, from the one list it reads.
        fn mount(&self, handle: &str) -> (String, Option<String>) {
            let mut found = self.tab_state(handle);
            if found.0 == "orphan" {
                let _ = self.reattach(handle);
                found = self.tab_state(handle);
            }
            found
        }

        /// `tab` when the pane is listed in a tab, `orphan` when it is listed with no tab, else `unknown`
        /// (gen3 `_tab_state`, `orca.py:702-710`).
        fn tab_state(&self, handle: &str) -> (String, Option<String>) {
            match self.list(None).ok().and_then(|rows| rows.into_iter().find(|row| row.handle == handle)) {
                None => ("unknown".to_owned(), None),
                Some(row) if row.orphaned => ("orphan".to_owned(), row.pane_key),
                Some(row) => ("tab".to_owned(), row.pane_key),
            }
        }

        /// A new tab for `start`, over the CLI: the reply (gen3 `Orca.start`'s create, `orca.py:668-676`).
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
            // Only a row naming its pty reads the daemon's log, so a host that names none costs nothing more
            // (gen3 `orca.py:493-495`).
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
                // PARKED, NOT LOST (gen3 `orca.py:503-512`): a row that still names its tab
                // (`recordedPaneKey`) has that tab in Orca's saved workspace, is connected and writable,
                // and is never reattached. Only an orphan whose tab is gone is `orphaned`.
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
                // gen3 `lastOutputAt` is epoch milliseconds (`orca.py:497,524`).
                let last_output_ms = row.get("lastOutputAt").and_then(|v| v.as_f64());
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
                    pane_key: samepane::pane_key(row),
                    last_output_s: last_output_ms.map(|ms| (now - ms / 1000.0).max(0.0)),
                });
            }
            Ok(rows)
        }
    }

    /// The placement walk: the folder `start` is filed under, from `seats.orca_place_order`.
    ///
    /// Ported from gen3 `Orca.place` (`orca.py:552-658`). A checkout is only a candidate:
    /// every answer is proved by `worktree show`. Only `selector_not_found` skips a candidate;
    /// any other refusal or unreadable call stops the walk before a caller retires its old pane.
    /// `project` asks `worktree current` in the seat's cwd. `folder` makes the configured small
    /// folder, adds it only if unknown, and proves it again. The order and folder remain settings.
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
                    // A project's own home need not contain its workers, but must be a checkout
                    // or this host's configured small folder (gen3 `_project_home`, :616-638).
                    if !is_checkout(&path) && (small.is_empty() || path != normalize(&expand_home(small))) {
                        tried.push(format!("home {folder} (a folder workspace, no checkout: Orca would watch every folder under it)"));
                        continue;
                    }
                    if known_place(host, &path, rung, &mut tried)? { return Ok(Some(path)); }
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
        // No rung answered: nothing is proven, so refusal names every candidate (gen3 `place`'s tail).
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

    /// The one bounded folder exception to the checkout rule (gen3 `_pane_folder`, :640-658).
    /// The rung answers or refuses; neither an add nor a local directory is registration proof.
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

    /// The folder a terminal row's ids name, for a row whose `worktreePath` is empty or null, or `None`
    /// (gen3 `_named_folder`, `orca.py:403-417`).
    ///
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

    /// The folder a terminal row is bound to, or `None` only for a DETACHED orphan that names no folder
    /// at all (gen3 `_placed`, `orca.py:419-440`).
    ///
    /// THE TWO DEFECTS THIS FUNCTION EXISTS FOR. `dc1a355376`: an empty `worktreePath` made the whole
    /// inventory UNKNOWN, so one parked pane blocked every room read; the ids (`named_folder`) now name
    /// it. `1bf4000bde`: a NULL `worktreePath` read as "bound to no room" and every custody reader
    /// skipped the row, so a live pane in a released room lost its claim. Here empty and null are ONE
    /// answer (`None`/`""` both fall through to the ids), and a pane that may still be live and names
    /// no folder is `Err` — a refusal, never a `None` that reads as "no room".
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

    /// Complete removal custody from `terminal list`'s array (gen3 `worktree_inventory`,
    /// `orca.py:528-550`): every row, skipped none, each binding resolved by [`placed`]. A missing
    /// array, an omitted binding, or an invalid/duplicate handle is `Err` — vacancy is never proven by a
    /// row the reader could not read.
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

    /// Say a detached orphan's unplaced state once per process (gen3 `_UNPLACED_SAID`, `orca.py:517-524`):
    /// it binds no room, so one dead record never makes the whole inventory UNKNOWN.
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

    /// A rung path holds another when it is the folder or an ancestor of it (gen3 `place`'s `holds`).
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

    /// Does `path` name a checkout (it has `.git`)? A folder workspace is never a placement
    /// (gen3 `place`, `orca.py:602-604`).
    fn is_checkout(path: &str) -> bool {
        std::path::Path::new(&expand_home(path)).join(".git").exists()
    }

    /// Expand a leading `~` against `$HOME` (a setting may spell the pane folder with `~`).
    pub fn expand_home(path: &str) -> String {
        if let Some(rest) = path.strip_prefix("~/") {
            let home = std::env::var("HOME").unwrap_or_default();
            return format!("{home}/{rest}");
        }
        path.to_owned()
    }

    /// Resolve an existing candidate as gen3's `realpath` does; for a not-yet-made folder,
    /// make it absolute and collapse `.`/`..`/duplicate separators.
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

    /// The adapter's CLI slots (gen3 `PROGRAMS`/`SENDS`/`TARGETS`/`TEXTS`/`SUBMITS`, `orca.py:23-30`).
    pub fn slots() -> Slots {
        let mut slots = Slots::default();
        slots.programs.push("orca");
        slots.sends.insert("orca", vec![vec!["terminal", "send"]]);
        slots.targets.insert("orca", vec!["--terminal"]);
        slots.texts.insert("orca", vec!["--text"]);
        slots.submits.insert("orca", vec!["--enter"]);
        slots
    }

    // -----------------------------------------------------------------------------------------
    // Vendor-shape readers (gen3 orca.py `_walk`/`pick`/`need`, `:348-381`) and the transport
    // primitives the verbs above use. Every read of an Orca reply goes through one of these, never
    // a bare subscript, so a moved shape is a refusal a person reads, not a panic (`orca.py:358-364`).
    // -----------------------------------------------------------------------------------------

    /// A required string read of a reply: the value at the first dotted `path` present, else a refusal
    /// naming the verb and every path tried (gen3 `need`, `orca.py:371-381`).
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

    /// The dotted value at `path`, or `None`. `nullable`/`allow_empty` retain an explicit final null or
    /// empty string instead of treating it as absent (gen3 `_walk`, `orca.py:348-355`).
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

    /// `{tabId: customTitle or title}` from `terminal list --include-visual-layouts` (gen3 `_tab_titles`,
    /// `orca.py:953-972`), read through [`walk`] only.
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

    /// The composer text from a `terminal read --screen` reply and its [`DraftState`] (gen3 `draft`,
    /// `orca.py:754-777`). An absent `terminal.draft` whose reply is a rendered screen falls back to the
    /// framed box ([`screen_draft`]); a screen that frames none stays `Missing`. An empty string with no
    /// screen is `Unknown` and can never authorize a send (`:775-776`).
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
                    if agy_ended(shown) {
                        return (String::new(), DraftState::String);
                    }
                }
                None
            }
            Some(v) => Some(v),
        };
        let state = match value {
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

    /// The text in a known CLI's input box on a rendered screen (`SCREEN_COMPOSERS`, `__init__.py:282-396`):
    /// `""` when it shows only its placeholder, the typed text when it shows some, or `None` when the
    /// screen frames no known box (which proves nothing either way). A box whose CLI `hints` names a suggestion
    /// footer, drawn below the box, holds that CLI's own autocomplete suggestion, not a person's typing: it reads `""`.
    fn screen_draft(lines: &[String], hints: &[(String, String)]) -> Option<String> {
        let rows: Vec<String> = lines.iter().map(|line| line.trim_end().to_owned()).collect();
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
                ScreenBox::Prompted { glyph, below, footer } => {
                    if let Some((_, found)) = prompted_draft(&rows, glyph, below, footer) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    /// One CLI's on-screen input box (gen3 `SCREEN_COMPOSERS`, `__init__.py:282-289`).
    enum ScreenBox {
        /// A box whose line sits between two rule lines (Devin).
        Framed { glyph: &'static str, placeholders: Vec<&'static str> },
        /// A box drawn as a bar (`glyph`) down its left edge to a [`BAR_EDGE`] bottom edge at the bar's column, the
        /// edge among the screen's last `within` non-blank rows; its first row is padding and its last its agent/model
        /// row, the rows between them the typing (OpenCode v2, gen3 d1c5482762 `"barred"`).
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
        /// rows (`below`, by their openings) down to its idle `footer` (agy: [`AGY_BOX`], [`prompted_draft`]).
        Prompted { glyph: &'static str, below: &'static [&'static str], footer: &'static str },
        /// A box with no frame, whose line must sit among the screen's last rows (cursor-agent).
        Unframed {
            glyph: &'static str,
            within: usize,
            right: Vec<&'static str>,
            placeholders: Vec<&'static str>,
        },
    }

    /// The shipped screen composers (gen3 `SCREEN_COMPOSERS`). A new CLI's box is data here.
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
                    "Run a command \u{2014} e.g., git status",
                    "Run a command \u{2014} e.g., ls",
                    "Run a command",
                ],
            },
            // OpenCode v2 (2.4.4), measured 12-05 19:27Z in a scratch tmux pane and on the live free seat's 12-03 pane
            // (gen3 d1c5482762, task/13447): an empty box draws `Ask anything… "<example>"`, the example one of the three
            // strings in the binary; mid-session it is blank. Orca names no draft for it, so the screen is the only read.
            ScreenBox::Barred {
                glyph: '\u{2503}',
                within: 3,
                placeholders: vec![
                    "Ask anything\u{2026} \"Fix a TODO in the codebase\"",
                    "Ask anything\u{2026} \"What is the tech stack of this project?\"",
                    "Ask anything\u{2026} \"Fix broken tests\"",
                ],
            },
            // gen3 0bc7bfc1da (2026-12-05): a grok pane's walled box. Orca names no `draft` for it, so
            // without this row every line typed to a hookless grok seat refused on an unread box; the
            // rows are fleet-rebuild-grok's pane of that day, its first inner row opening with U+276F and
            // no placeholder (grok 2.0.9 draws none). Its autocomplete suggestion draws in the box as text; the footer
            // it adds then (`seats.screen_suggestion_hints`, measured 12-06 on the same pane) says it is one.
            ScreenBox::Walled {
                cli: "grok",
                glyph: "\u{276f}",
                within: 3,
                placeholders: Vec::new(),
            },
            // agy (Antigravity CLI): Orca names no draft for its pane, so before this row every line typed to an agy seat
            // (`fleet seat type`, `fleet seat fold --from-session`) refused on "the pane's input box is unknown (draft Missing)"
            // (12-15 03:45Z). Its idle box is gen3's measured empty composer; a typed one keeps the same frame.
            AGY_BOX,
            // pi (@earendil-works/pi-coding-agent 1.0.2, pi-tui `Editor.render`): its editor is a rule line, the typed
            // rows, a rule line, then its footer (the cwd row, the stats row `↑59M ↓327k 72.6%/216k (auto)  model`, any
            // extension status rows; an open autocomplete list draws between the bottom rule and the footer). It draws
            // no glyph and no placeholder, and Orca names no draft for it, so before this row every line typed to a
            // pi pane (a relaunch's first turn, `fleet seat type`) refused on "its input box is unknown (draft
            // Missing)": fleet-rebuild-qwen's pane term_9fc34c18 12-12 08:47Z, its screen read with the empty box as two
            // adjacent rules (Orca's screen read drops blank rows, so the cursor row of an empty box is not there).
            // Last, so every box above that names a glyph is tried first.
            ScreenBox::Ruled { within: 12, footer: pi_stats_row },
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

    /// `seats.screen_suggestion_hints` as `(cli, hint)` pairs (`<cli>=<footer text>` words). A setting that does not
    /// read names no hint, so every composer's text stays a draft and the typer refuses, as before the setting.
    fn suggestion_hints(settings: &dyn Settings) -> Vec<(String, String)> {
        settings
            .words("seats.screen_suggestion_hints")
            .unwrap_or_default()
            .iter()
            .filter_map(|word| word.split_once('='))
            .map(|(cli, hint)| (cli.trim().to_owned(), hint.trim().to_owned()))
            .filter(|(cli, hint)| !cli.is_empty() && !hint.is_empty())
            .collect()
    }

    /// The indices of the screen's last `within` non-blank rows (gen3 `tail = [i for i, row in enumerate(rows)
    /// if row.strip()][-within:]`).
    fn tail_rows(rows: &[String], within: usize) -> Vec<usize> {
        let nonblank: Vec<usize> = (0..rows.len()).filter(|&i| !rows[i].trim().is_empty()).collect();
        nonblank[nonblank.len().saturating_sub(within)..].to_vec()
    }

    /// A row edged by `left` and `right` after trimming (gen3 `_edged`, `__init__.py:396-398`).
    fn edged(row: &str, left: char, right: char) -> bool {
        let s = row.trim();
        s.chars().count() >= 2 && s.starts_with(left) && s.ends_with(right)
    }

    /// A barred box's bottom edge (gen3 `BAR_EDGE`): its corner, then upper half blocks.
    const BAR_EDGE: &str = "\u{2579}\u{2580}";

    /// The text in a barred box whose bottom edge is among the screen's last `within` non-blank rows, else None (gen3
    /// `_barred_draft`): the bar runs unbroken in the edge's column from the box's padding row down to its agent/model
    /// row. A neighbour's columns past the box are its own. Columns count chars, as Python's str indexes.
    fn barred_draft(rows: &[String], glyph: char, within: usize, placeholders: &[&str]) -> Option<String> {
        let bottom = *tail_rows(rows, within).iter().rev().find(|&&i| rows[i].trim_start().starts_with(BAR_EDGE))?;
        let col = rows[bottom].chars().count() - rows[bottom].trim_start().chars().count();
        let barred = |row: &str| {
            let mut chars = row.chars();
            let lead: String = chars.by_ref().take(col).collect();
            lead.chars().count() == col && lead.trim().is_empty() && chars.next() == Some(glyph)
        };
        let mut top = bottom;
        while top > 0 && barred(&rows[top - 1]) {
            top -= 1;
        }
        let inner: Vec<String> = rows[top..bottom].iter().map(|r| r.chars().skip(col + 1).collect::<String>().trim().to_owned()).collect();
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

    /// The text in a whole walled box whose bottom edge is among the screen's last `within` non-blank rows,
    /// else `None`: a `╭..╮` top edge, `│` walls and a `╰..╯` bottom edge, its first inner row opening with
    /// the prompt glyph (gen3 `_walled_draft`, `__init__.py:401-421`). A row below the box carrying `suggestion`
    /// (the CLI's "accept suggestion" footer) makes the box's text the CLI's own suggestion: the box reads `""`.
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

    /// One row inside a walled box, its wall chars and padding stripped (gen3 `rows[i].strip()[1:-1].strip()`).
    fn unwalled(row: &str) -> String {
        let cs: Vec<char> = row.trim().chars().collect();
        cs.get(1..cs.len().saturating_sub(1)).map(|m| m.iter().collect::<String>().trim().to_owned()).unwrap_or_default()
    }

    /// A box's text: its first row, then any further rows below it joined by newlines (gen3's
    /// `"\n".join([first] + extra).strip() if any(extra) else first`).
    fn join_first(first: String, extra: &[&str]) -> String {
        if extra.iter().all(|e| e.is_empty()) { return first; }
        std::iter::once(first.as_str()).chain(extra.iter().copied()).collect::<Vec<_>>().join("\n").trim().to_owned()
    }

    /// `""` for an empty box (nothing, a placeholder, or one cut to the width with an ellipsis), else the
    /// text typed in it (gen3 `_box_text`, `__init__.py:360-370`).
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

    /// An agy (Antigravity) End-of-turn failure screen with an empty composer: True when the reply is a
    /// rendered screen whose draft field is empty and whose tail carries a native failure (gen3
    /// `_agy_ended`, `orca.py:741-748`). The retry seconds are the caller's when it needs them; the
    /// draft read only needs the boolean.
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

    /// Whether the native agy failure screen shows directly over the current empty composer (gen3
    /// `agy_failure_screen`, `__init__.py:324-357`). Only the presence of a native warning is needed to
    /// treat the empty composer as a measured empty box.
    fn agy_failure_screen(lines: &[String]) -> bool {
        let rows: Vec<String> = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim_end().to_owned())
            .collect();
        let Some(end) = agy_composer_end(&rows) else { return false };
        // The warning sits three rows above the composer's end (gen3 `:336`).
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

    /// Index just past a whole EMPTY agy composer (gen3 `_agy_composer_end`, `__init__.py:325-344`): [`prompted_draft`] over
    /// agy's box ([`AGY_BOX`]) when it reads `""`.
    fn agy_composer_end(rows: &[String]) -> Option<usize> {
        let ScreenBox::Prompted { glyph, below, footer } = AGY_BOX else { return None };
        prompted_draft(rows, glyph, below, footer).filter(|(_, text)| text.is_empty()).map(|(at, _)| at + 1)
    }

    /// agy's (Antigravity CLI) box, measured on its idle panes (12-01 screens; 12-15 `tests/fixtures/agy-idle-composer.json`).
    const AGY_BOX: ScreenBox = ScreenBox::Prompted { glyph: ">", below: &["\u{25cf} [", "\u{2193} "], footer: "? for shortcuts" };

    /// The text in a prompted box ([`ScreenBox::Prompted`]) with the index of its prompt row among the screen's non-blank
    /// rows, else `None`. The box is whole: its prompt row (`glyph` alone, or `glyph` then its typing) right under a rule
    /// line, the same rule below its typed rows, then only rules and the CLI's own task rows (`below`) down to its idle
    /// `footer` (or a last rule). A working footer, output under the box, or a partial frame proves nothing (gen3
    /// `_agy_composer_end`, which read the empty box only).
    fn prompted_draft(rows: &[String], glyph: &str, below: &[&str], footer: &str) -> Option<(usize, String)> {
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
            if !(last.starts_with(footer) || only_rule(last)) {
                return None;
            }
        }
        let first = box_text(&rows[at][glyph.len()..], &[], &[]);
        let extra: Vec<&str> = rows[at + 1..close].iter().map(|r| r.trim()).collect();
        Some((at, join_first(first, &extra)))
    }

    /// A bare shell Orca restored at login: `user@host: ~/path` (gen3 `SHELL_PROMPT`, `orca.py:95`).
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

    /// The wall-clock start used by `replace`'s retirement wait: `seats.exit_wait_s` is the caller's when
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
    }
}

/// The tmux adapter (gen3 `fleetd/seats/hosts/tmux.py`): a seat is a detached session named
/// `<prefix><seat>`; a node host runs the same argv over ssh.
pub mod tmux {
    use super::*;
    use crate::clock::{self, SharedClock};

    /// The tmux adapter. The session prefix, exe and node are configuration.
    pub struct Tmux {
        exe: String,
        prefix: String,
        width: i64,
        height: i64,
        host_timeout_s: f64,
        node: Option<String>,
        /// The ssh program a node's tmux runs through (`seats.node_census_ssh`, gen3 `_ssh`,
        /// `tmux.py:143-144`).
        node_ssh: String,
        /// The seconds one request to a node may take (`seats.node_census_timeout_s`, gen3
        /// `Census.read_node`, `procs.py:658`: the node census read runs under this timeout, and
        /// a timeout is UNKNOWN, never authoritative absence).
        node_timeout_s: f64,
        /// How long a replaced pane's new process has to prove a new generation
        /// (`seats.exit_wait_s`, gen3 `_respawn`, `tmux.py:432`).
        exit_wait_s: f64,
        /// The bound a node's response is read under (`seats.node_census_bytes_max`, gen3
        /// `nodecensus.py:59,84`: `Reader.__call__` and `Reader.relaunch` each hand
        /// `limit=int(self.home.setting("seats.node_census_bytes_max"))` to `transport.alias_command`,
        /// which reads a node's stdout spooled at most `limit + 1` bytes and refuses the read past the
        /// bound — `fabd/transport.py:314-321` `ValueError("node census response exceeded its byte
        /// bound")`, so an oversized response is UNKNOWN, never a parsed answer).
        node_bytes_max: i64,
        /// The clock a pane's quiet time is read against (the real one unless injected).
        clock: SharedClock,
    }

    impl Tmux {
        /// Build the adapter from settings; `node` reaches a node's tmux over its ssh alias.
        pub fn new(settings: &dyn Settings, node: Option<&str>) -> Result<Self, HostError> {
            Ok(Self {
                exe: settings.text("seats.tmux_exe")?,
                prefix: settings.text("seats.tmux_session_prefix")?,
                width: settings.count("seats.tmux_width")?,
                height: settings.count("seats.tmux_height")?,
                host_timeout_s: settings.number("seats.host_timeout_s")?,
                node: node.map(str::to_owned),
                // gen3 reads these only when a call or a respawn needs them; this port resolves them at
                // build so a missing key is an unreadable host, never a literal (DECISIONS.md "No
                // hardcodes"). Each is a shipped default (`seats.node_census_ssh` = `ssh`,
                // `seats.exit_wait_s` = 30, `seats.node_census_bytes_max` = 4194304) and
                // [`crate::host::tmux`] tests supply them.
                node_ssh: settings
                    .text("seats.node_census_ssh")
                    .unwrap_or_else(|_| "ssh".to_owned()),
                // The shipped default (`seats.node_census_timeout_s` = 2); a node request runs under
                // it, as gen3's `read_node` passes it as the node read's timeout (procs.py:658).
                node_timeout_s: settings
                    .number("seats.node_census_timeout_s")
                    .unwrap_or(TMUX_NODE_CENSUS_TIMEOUT_DEFAULT_S),
                exit_wait_s: settings
                    .number("seats.exit_wait_s")
                    .unwrap_or(TMUX_EXIT_WAIT_DEFAULT_S),
                node_bytes_max: settings
                    .count("seats.node_census_bytes_max")
                    .unwrap_or(NODE_CENSUS_BYTES_MAX_DEFAULT),
                clock: clock::system(),
            })
        }

        /// The same adapter reading quiet times against `clock` instead of the process clock.
        pub fn with_clock(mut self, clock: SharedClock) -> Self {
            self.clock = clock;
            self
        }

        /// The session name a seat's pane is: `.` and `:` become `_`, as tmux itself writes them
        /// (gen3 `session_name`, `tmux.py:125-127`).
        pub fn session_name(&self, seat: &str) -> String {
            let mut out = String::with_capacity(self.prefix.len() + seat.len());
            out.push_str(&self.prefix);
            for c in seat.chars() {
                out.push(if c == '.' || c == ':' { '_' } else { c });
            }
            out
        }

        /// The node this adapter reaches, or `None` for this box.
        pub fn node(&self) -> Option<&str> {
            self.node.as_deref()
        }

        /// The cap a call runs under: `seats.host_timeout_s`, or `timeout` clamped into it (gen3
        /// `_call`, `tmux.py:171-184`). `None` is the full configured cap, never an unbounded wait.
        /// A node's request additionally runs under `seats.node_census_timeout_s` (gen3
        /// `Census.read_node`, `procs.py:658`): the setting is the bound one node request may take.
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

        /// [`Tmux::cap`] for a test that pins the timeout guard's value (the NAMED UNBOUNDED tooth).
        pub fn cap_for_test(&self, timeout: Option<f64>) -> f64 {
            self.cap(timeout)
        }

        /// The seat a start names (`FLEET_CHAT_NAME` in the launch env, gen3 `_new_session`,
        /// `tmux.py:271-273`), or the refusal naming what the start omitted.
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

        /// The label a call's error names: `tmux <verb>`, plus `on <node>` where a node is reached
        /// (gen3 `_call`, `tmux.py:174`).
        fn label(&self, verb: &str) -> String {
            match &self.node {
                None => format!("tmux {verb}"),
                Some(node) => format!("tmux {verb} on {node}"),
            }
        }

        /// The argv of one tmux call: this box's resolved tmux, or the node's tmux run through its ssh
        /// alias (gen3 `_argv`, `tmux.py:146-161`).
        ///
        /// `allow_empty` admits an empty word (tmux's `capture-pane` start flag or a blank keystroke,
        /// `tmux.py:159`); the ssh builder here never admits a NUL, as gen3
        /// (`fabd/transport.py:284-286`) does not.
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
                // The one node door (super::alias_argv), which a node seat's relaunch takes too.
                Some(node) => alias_argv(&self.node_ssh, node, words, allow_empty)
                    .map_err(|why| HostError::unreadable(format!("{label} on {node}: {why}"))),
            }
        }

        /// One tmux call -> its stdout, or [`HostError`] naming the verb and tmux's own reason (gen3
        /// `_call`, `tmux.py:171-184`).
        ///
        /// FAIL CLOSED: an unspawnable CLI, a timeout or a non-zero exit is `Unreadable`, never an empty
        /// success. The reason keeps the exit code and tmux's own last line, so `list` can tell "no
        /// server" (`tmux.py:194`) from a real refusal.
        fn call(
            &self,
            words: &[&str],
            timeout: Option<f64>,
            allow_empty: bool,
        ) -> Result<String, HostError> {
            let label = self.label(words[0]);
            let argv = self.argv(
                &words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>(),
                &label,
                allow_empty,
            )?;
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            cmd.stdin(std::process::Stdio::null());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            let output = match run_capped(&mut cmd, self.cap(timeout)) {
                Ok(output) => output,
                Err(why) => return Err(HostError::unreadable(format!("{label}: {why}"))),
            };
            if self.node.is_some() && output.stdout.len() as i64 > self.node_bytes_max {
                // gen3 `transport.alias_command` (`fabd/transport.py:314-321`): a node's response is
                // spooled and read at most `limit + 1` bytes, and one over
                // `seats.node_census_bytes_max` (`nodecensus.py:59,84`'s limit) fails the read itself —
                // UNKNOWN, never a parsed answer.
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

    /// What `list-panes -a -F` prints per pane (gen3 `_FIELDS`/`_FORMAT`, `tmux.py:55-59`). A session
    /// name holds no `:` (tmux writes one as `_`), so a folder holding `:` still reads whole from the
    /// last field.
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

    /// The default `seats.exit_wait_s` (gen3 `defaults.d/seats.json:1694`), read when the caller's
    /// settings do not name it.
    const TMUX_EXIT_WAIT_DEFAULT_S: f64 = 30.0;
    /// The shipped `seats.node_census_timeout_s` (gen5's catalog ships 2): one node resident
    /// metadata request may take this long; a timeout is UNKNOWN, never authoritative absence.
    const TMUX_NODE_CENSUS_TIMEOUT_DEFAULT_S: f64 = 2.0;

    /// The default `seats.node_census_bytes_max` (gen3 `defaults.d/seats.json:2594-2600`), read when
    /// the caller's settings do not name it.
    const NODE_CENSUS_BYTES_MAX_DEFAULT: i64 = 4_194_304;

    /// tmux's answer when no server runs on its socket: no session, not a refusal (gen3 `_NO_SERVER`,
    /// `tmux.py:60-61`).
    fn is_no_server(said: &str) -> bool {
        let low = said.to_ascii_lowercase();
        low.contains("no server running")
            || (low.contains("error connecting to") && low.contains("(no such file or directory)"))
    }

    /// The agent a pane's foreground command names: `claude` for Claude Code, whose native binary runs
    /// as its version (`2.1.331`), else `None` (gen3 `_agent`, `tmux.py:117-122`). A host-named agent is
    /// what a typer asks before it reads a box (gen3 `draft_counts`).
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

    /// One `list-panes` row projected to a [`Pane`], or the reason the row would not parse (gen3 `list`,
    /// `tmux.py:198-220`).
    ///
    /// A row that does not split into exactly [`LIST_FIELDS`] parts is UNREADABLE, never skipped: a
    /// skipped row is a pane the caller cannot see. A row whose name lacks the prefix, whose window or
    /// pane is not active, or which repeats a name already seen is dropped from the DISPLAY list, as gen3
    /// drops it (`:205-206`).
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
        let quiet = activity
            .parse::<i64>()
            .ok()
            .map(|at| (now - at as f64).max(0.0));
        Ok(Some(Pane {
            handle: name.to_owned(),
            title: Some(name[prefix.len()..].to_owned()),
            cwd: (!cwd.is_empty()).then(|| cwd.to_owned()),
            alive,
            leader,
            last_output_s: quiet,
            agent: if alive { agent_of(command) } else { None },
            ..Pane::default()
        }))
    }

    impl PaneHost for Tmux {
        fn name(&self) -> &str {
            "tmux"
        }

        fn present(&self) -> bool {
            // A node host is present when its ssh reaches; this box when its tmux resolves (gen3
            // `present`, `tmux.py:186-187`).
            match &self.node {
                None => which(&self.exe).is_some(),
                Some(_) => which(&self.node_ssh).is_some(),
            }
        }

        fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            // gen3 `Tmux.list` (`tmux.py:189-220`): one row per seat session, its active pane. NO SERVER
            // is an EMPTY list (`:194`); a CLIPPED format is not. Every field is required, so a parse that
            // drops an extra field FAILS rather than returning a shorter row.
            let format = LIST_FIELDS.join(":");
            // A server that closes while it is asked (its last session just ended) says so and answers nothing. The next
            // ask reads what is there now; one that keeps exiting stays an error.
            let ask = || self.call(&["list-panes", "-a", "-F", &format], timeout, false);
            let closing = |r: &Result<String, HostError>| r.as_ref().is_err_and(|e| e.to_string().contains("server exited unexpectedly"));
            let mut said = ask();
            for _ in 0..2 {
                if !closing(&said) { break; }
                std::thread::sleep(std::time::Duration::from_millis(20));
                said = ask();
            }
            let out = match said {
                Ok(out) => out,
                Err(err) => return no_server_or(err, true).map(|_: Option<()>| Vec::new()),
            };
            self.list_rows(&out)
        }

        fn start(&self, start: &Start) -> Result<String, HostError> {
            // gen3 `Tmux.start`/`_new_session` (`tmux.py:269-283`): a detached session for the seat the
            // start names, sized by seats.tmux_width/height, running `start.line`. A node's pane starts
            // on the node (`_local_only`, `:163-166`).
            self.local_only("new-session")?;
            let seat = Self::seat_of(start)?;
            check_cwd(&start.cwd, "new-session")?;
            let name = self.session_name(&seat);
            let command = self.new_session_words(&name, start);
            let refs: Vec<&str> = command.iter().map(String::as_str).collect();
            self.call(&refs, None, false)?;
            Ok(name)
        }

        fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
            // gen3 `Tmux.tail` (`tmux.py:291-297`): `capture-pane -p -t =<h>: -S -<N>`, trailing blank
            // rows dropped, the last `lines` kept. The blank-start flag is an EMPTY word, which gen3
            // admits (`-S -0` stays whole).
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
            // gen3 `Tmux.send` (`tmux.py:299-305`): text goes literally (`-l --`, so a leading dash is
            // no flag) when non-empty; Enter is its OWN call, guarded independently, so a send-keys hook
            // between input and submission cannot swallow it.
            let target = format!("={handle}:");
            if !text.is_empty() {
                self.call(&["send-keys", "-t", &target, "-l", "--", text], None, false)?;
            }
            if enter {
                self.call(&["send-keys", "-t", &target, "Enter"], None, false)?;
            }
            Ok(())
        }

        fn stop(&self, handle: &str) -> Result<(), HostError> {
            // gen3 `Tmux.stop` (`tmux.py:327-328`): `kill-session -t =<h>` (exact, not a prefix match).
            let target = format!("={handle}");
            self.call(&["kill-session", "-t", &target], None, false)
                .map(|_| ())
        }

        fn draft(&self, handle: &str) -> Option<Draft> {
            // gen3 `Tmux.draft` (`tmux.py:222-236`): tmux reads no INPUT BOX, so the box read is the row
            // under the cursor, in ONE tmux call (`display-message #{cursor_y}`, then `capture-pane`). The
            // text is a MEASURED string (state `String`), so a send gate reads it as the screen shows it. A
            // cursor row that will not parse, or a failed call, is `Err`, NEVER a value claiming the box is
            // empty: gen3 raises `TmuxRefused` here (`:234`), and `None` would tell a caller "no box read".
            //
            // This is the presence READ (`recut.py:110-113` drives `host.draft` through
            // `presence.attended`/`boxed_send`), NOT the fold draft-STASH arm. The stash arm
            // (`autofold.py:3191` `draft_capable` -> `foldresume.draft_arm`) needs native Ctrl+S custody
            // (`send_fold_stash`), which gen3 tmux deliberately refuses (`tmux.py:313-316`): that capability
            // is genuinely absent and lives in a different slot, not here. A `None` here would be the old
            // stub: it makes `boxed_send`/`attended` read "no draft slot" (`host.rs:688`, `:958`) and never
            // see a person typing in a tmux pane, the harm `Tmux.draft` exists to prevent.
            Some(self.draft_read(handle))
        }

        fn reads_composer(&self) -> bool {
            // gen3 `Tmux.reads_composer = False` (`tmux.py:139`): the draft read above is the cursor's screen row.
            false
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
            // gen3 `Tmux.send_fold_input` (`tmux.py:307-325`): one live pane under this handle led by the same session
            // leader in the inventory, the cursor row still reading `expected`, then the keys, each inside an
            // `if-shell -F` whose guard is the generation that inventory captured (`send` with a `_Pane`,
            // `tmux.py:299-305`, `:285-288`). A pane respawned between the check and the keys fails the guard on
            // tmux's own queue and nothing is typed into its new process. enter=false (the draft-stash keystroke) is
            // refused: tmux proves no native stash custody.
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
            if !text.is_empty() {
                self.pane_command(only, &["send-keys", "-t", &only.pane_id, "-l", "--", text])?;
            }
            self.pane_command(only, &["send-keys", "-t", &only.pane_id, "Enter"])?;
            Ok(true)
        }

        fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> {
            // gen3 `Tmux.replace` (`tmux.py:392-398`): a node refuses (`_local_only`, `:163-166`); a
            // missing start folder refuses before any tmux runs (`_check_cwd`, `:263-267`); a proven live
            // pane is respawned in place with `-k` and its new generation proved (`_respawn`,
            // `:430-445`).
            self.local_only("respawn-pane")?;
            check_cwd(&start.cwd, "respawn-pane")?;
            let pane = self.live_pane(handle)?;
            self.respawn(&pane, start)
        }
    }

    /// The generation a live pane is pinned to: its server incarnation, session, pane id, leader, pty and
    /// dead flag (gen3 `_Pane.generation`, `tmux.py:86-88`). A `respawn` proves a NEW generation; a guarded
    /// send proves the captured one still stands.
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
        /// gen3 `_Pane.generation` (`tmux.py:86-88`): what `GENERATION` prints for this pane.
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

        /// gen3 `_Pane.target` (`tmux.py:82-84`): `<session id>:.<pane id>`.
        fn target(&self) -> String {
            format!("{}:.{}", self.session_id, self.pane_id)
        }
    }

    /// `#{==:fmt,value}` with the value's `#`, `,` and `}` escaped (gen3 `_equals`, `tmux.py:91-93`).
    fn equals(fmt: &str, value: &str) -> String {
        let literal = value.replace('#', "##").replace(',', "#,").replace('}', "#}");
        format!("#{{==:{fmt},{literal}}}")
    }

    /// One tmux command as the words `if-shell` parses (gen3 `_command_line`, `tmux.py:100-106`): shell
    /// quoting, and a `%` word quoted too, since tmux reads `%if` and its kin as parser directives.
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

    /// The success branch's trailing marker and the else branch's (gen3 `_ACCEPTED`/`_REFUSED`, `tmux.py:66-67`).
    const ACCEPTED: &str = "ACCEPTED";
    const REFUSED: &str = "REFUSED";

    impl Tmux {
        /// Run `words` on `pane` only while its captured generation still stands, in its own session
        /// (gen3 `_pane_command` and `_guarded`, `tmux.py:285-288`, `:335-346`). `if-shell -F` evaluates the
        /// guard and runs the command on the same server queue; a false guard (a missing target included) can
        /// exit 0, so only the body's trailing ACCEPTED marker reads as done.
        fn pane_command(&self, pane: &Generation, words: &[&str]) -> Result<String, HostError> {
            let guard = format!(
                "#{{&&:{},{}}}",
                equals(GENERATION, &pane.stamp()),
                equals("#{session_name}", &pane.handle)
            );
            let target = pane.target();
            let body = format!("{} ; display-message -p {ACCEPTED}", command_line(words));
            let refused = format!("display-message -p {REFUSED}");
            let out = self.call(&["if-shell", "-F", "-t", &target, &guard, &body, &refused], None, false)?;
            let out = out.strip_suffix('\n').unwrap_or(&out);
            let (data, status) = out.rsplit_once('\n').unwrap_or(("", out));
            if status != ACCEPTED {
                return Err(HostError::refused(format!(
                    "tmux {}: captured {target} custody changed or is unknown",
                    words[0]
                )));
            }
            Ok(data.to_owned())
        }

        /// A node's pane starts on the node, never from this box (gen3 `_local_only`,
        /// `tmux.py:163-166`).
        fn local_only(&self, verb: &str) -> Result<(), HostError> {
            match &self.node {
                None => Ok(()),
                Some(node) => Err(HostError::refused(format!(
                    "tmux {verb} on {node}: a node's pane is started by its node's own relaunch \
                     (`fleet seat relaunch SEAT`), never from this box"
                ))),
            }
        }

        /// The rows of a `list-panes` reply (gen3 `list`, `tmux.py:197-220`).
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
                rows.push(row);
            }
            Ok(rows)
        }

        /// The `new-session` words for a seat's session (gen3 `_new_session`, `tmux.py:269-277`). The one
        /// shell line a pane runs is `start.line`.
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
                start.line.clone(),
            ]
        }

        /// The row under the pane's cursor as the screen shows it (gen3 `draft`, `tmux.py:222-236`).
        fn draft_read(&self, handle: &str) -> Draft {
            let target = format!("={handle}:");
            // TWO tmux commands on ONE call, separated by `;` (gen3 `:228-229`).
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
            // gen3 `screen[row].rstrip()`: trailing whitespace only, never the leading prompt glyph.
            Ok((
                screen[row as usize].trim_end().to_owned(),
                DraftState::String,
            ))
        }

        /// Every pane's generation on one server queue, or `None` for a server with no sessions (gen3
        /// `_inventory`, `tmux.py:348-376`).
        ///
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

        /// The unique live pane named `handle`, with its generation proved (gen3 `_live_pane`,
        /// `tmux.py:378-385`). Zero or several matches, a zero leader, or a pty that is not a device path
        /// REFUSES: a replace that guessed would kill the wrong terminal.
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

        /// Respawn the pane in place and prove a NEW process generation (gen3 `_respawn`,
        /// `tmux.py:430-445`); no `-k` here, because the caller proved the pane live and `-k` would kill
        /// a live process the inventory raced.
        fn respawn(&self, pane: &Generation, start: &Start) -> Result<String, HostError> {
            self.call(
                &[
                    "respawn-pane",
                    "-t",
                    &pane.pane_id,
                    "-c",
                    &start.cwd,
                    &start.line,
                ],
                None,
                false,
            )?;
            let deadline = now_secs() + self.exit_wait_s.max(0.0);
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
                if now_secs() >= deadline {
                    return Err(HostError::unreadable(format!(
                        "tmux respawn-pane: {} ({}) did not prove a new process generation (old leader \
                         {:?})",
                        pane.handle, pane.pane_id, pane.leader
                    )));
                }
                sleep_short(0.05_f64.min((deadline - now_secs()).max(0.0)));
            }
        }
    }

    /// `#{pid}|#{start_time}` — two positive integers, else the server stamp is unreadable (gen3
    /// `_inventory`, `tmux.py:360-361`).
    fn valid_server_stamp(stamp: &str) -> bool {
        match stamp.split_once('|') {
            Some((pid, start)) => positive_int(pid) && positive_int(start),
            None => false,
        }
    }

    fn positive_int(word: &str) -> bool {
        !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) && !word.starts_with('0')
    }

    /// `$<n>` (gen3 `_inventory`, `tmux.py:371`).
    fn valid_session_id(word: &str) -> bool {
        word.strip_prefix('$')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    }

    /// `%<n>` (gen3 `_inventory`, `tmux.py:371`).
    fn valid_pane_id(word: &str) -> bool {
        word.strip_prefix('%')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    }

    /// `/dev/[\w/.-]+` (gen3 `_live_pane`, `tmux.py:383`, `re.ASCII`).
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

    /// `#{pid}|#{start_time}|#{session_id}|#{pane_id}|#{pane_pid}|#{pane_tty}|#{pane_dead}` (gen3
    /// `_GENERATION`, `tmux.py:63-65`).
    const GENERATION: &str =
        "#{pid}|#{start_time}|#{session_id}|#{pane_id}|#{pane_pid}|#{pane_tty}|#{pane_dead}";

    /// `Ok(None)` when `err` is tmux's "no server" and `empty_is_absence`; else the error. A list that
    /// answers no server is an EMPTY list, not a refusal (gen3 `tmux.py:194`, `:243-245`, `:355-357`).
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

    /// A start whose `cwd` is not a folder on this host refuses before any tmux runs (gen3 `_check_cwd`,
    /// `tmux.py:263-267`): tmux silently falls back to the home folder otherwise.
    fn check_cwd(cwd: &str, verb: &str) -> Result<(), HostError> {
        if cwd.is_empty() || !std::path::Path::new(cwd).is_dir() {
            return Err(HostError::refused(format!(
                "tmux {verb}: {cwd} is not a folder on this host, so nothing was started"
            )));
        }
        Ok(())
    }

    impl Tmux {
        /// The width setting (`seats.tmux_width`).
        pub fn width(&self) -> i64 {
            self.width
        }

        /// The height setting (`seats.tmux_height`).
        pub fn height(&self) -> i64 {
            self.height
        }
    }

    /// The adapter's CLI slots (gen3 `PROGRAMS`/`SENDS`/`TARGETS`/`TEXTS`/`SUBMITS`, `tmux.py:28-38`).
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
}

/// The headless adapter (gen3 `fleetd/seats/hosts/headless.py`): a seat with no terminal app; a pane is
/// a process in its own session, whose output goes to a file, and its record survives this process.
///
/// Its `send` REFUSES by name: a headless pane reads no typed input (gen3 `headless.py:106-108`), which
/// is what makes the adapter seam honest — a seat on a box with no terminal app starts and reads the
/// same way, and a typer is told there is no box rather than typing into nothing.
pub mod headless {
    use super::*;
    use crate::clock::{self, SharedClock};
    use std::os::unix::process::CommandExt;

    /// The command a headless pane runs every start (gen3 `headless.py:84`): `/bin/sh -c <line>`. A
    /// literal, not a setting: gen3 names the shell itself, and a seat's command line is already the
    /// caller's (`Start.line`). It is not a policy, a limit or a path into fleet's own state, so
    /// DECISIONS' no-hardcodes does not reach it.
    const SHELL: &str = "/bin/sh";

    /// One pane's record as `start` wrote it (gen3 `headless.py:88-90`): the fields `tail` and `stop`
    /// act on. Only the raw record carries the log path, pid and start time; the display [`Pane`] row
    /// does not.
    struct Record {
        pid: i64,
        start: Option<i64>,
        log: std::path::PathBuf,
    }

    /// Python's `str.splitlines()`: cut on every boundary Python cuts on (`\n`, `\r\n`, `\r`, `\v`,
    /// `\f`, `\x1c`-`\x1e`, `\x85`, ` `, ` `). gen3's `tail` reads the log with
    /// `stream.read().splitlines()` (`headless.py:100-101`), so a TUI's `\r` redraws count as lines
    /// exactly as gen3 counts them. (Twin of the same rule in `fleetd-chat`'s outbound guard and
    /// `fleetd-tasks`' cards; its shared home is `fleetd_infra::text`, outside this lane's cone.)
    fn py_splitlines(text: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut start = 0;
        let mut chars = text.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if matches!(
                c,
                '\n' | '\r'
                    | '\x0b'
                    | '\x0c'
                    | '\x1c'
                    | '\x1d'
                    | '\x1e'
                    | '\u{85}'
                    | '\u{2028}'
                    | '\u{2029}'
            ) {
                out.push(&text[start..i]);
                let mut end = i + c.len_utf8();
                if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                    chars.next();
                    end += 1;
                }
                start = end;
            }
        }
        if start < text.len() {
            out.push(&text[start..]);
        }
        out
    }

    /// The headless adapter. Its panes live under `<state_root>/panes` (gen3 `headless.py:27-31`).
    pub struct Headless {
        panes: std::path::PathBuf,
        /// The clock a pane's quiet time is read against (the real one unless injected).
        clock: SharedClock,
        /// The procfs root the pid guard reads: `/proc`, or a fake estate's (as [`crate::census::RealProc`]'s `root`).
        pub proc: std::path::PathBuf,
    }

    impl Headless {
        /// Build the adapter from settings; the state root is `seats.headless_state_root` when set, else
        /// `seats.state_root`, else the process's own `FLEETD_STATE_ROOT` (the staging template sets it and
        /// neither setting is shipped). An empty root is a refusal, never a default: a caller with none of
        /// the three is refused, and the panes never land in a guessed shared folder.
        pub fn new(settings: &dyn Settings) -> Result<Self, HostError> {
            let root = settings
                .text("seats.headless_state_root")
                .or_else(|_| settings.text("seats.state_root"))
                .or_else(|_| {
                    std::env::var("FLEETD_STATE_ROOT").map_err(|_| {
                        HostError::refused(
                            "the headless host keeps its panes under a state root, and this caller has none",
                        )
                    })
                })?;
            if root.trim().is_empty() {
                return Err(HostError::refused(
                    "the headless host keeps its panes under a state root, and this caller has none",
                ));
            }
            Ok(Self {
                panes: std::path::Path::new(&root).join("panes"),
                clock: clock::system(),
                proc: std::path::PathBuf::from("/proc"),
            })
        }

        /// The same adapter reading quiet times against `clock` instead of the process clock.
        pub fn with_clock(mut self, clock: SharedClock) -> Self {
            self.clock = clock;
            self
        }

        /// The folder the pane records live in.
        pub fn panes(&self) -> &std::path::Path {
            &self.panes
        }

        /// The start-time of `pid` (gen3 `_starttime`, `headless.py:17-24`) through the one stat reader,
        /// [`crate::lifecycle::RealStat`]: `Ok(None)` once the pid is proven gone (no entry, or a zombie, so a dead
        /// pane reads not-alive), `Err` when the stat would not read. gen3 folds both into `None`; here an unread
        /// stat is UNKNOWN, never a dead pane or a stopped one.
        fn starttime(&self, pid: i64) -> Result<Option<i64>, String> {
            use crate::lifecycle::{StatRead, StatSource};
            match crate::lifecycle::RealStat::at(&self.proc).stat(pid) {
                StatRead::Read(birth) => i64::try_from(birth.starttime).map(Some).map_err(|_| format!("pid {pid}'s start time is out of range")),
                StatRead::Gone => Ok(None),
                StatRead::Unread => Err(format!("{}/{pid}/stat would not read", self.proc.display())),
            }
        }

        /// One pane's raw record by handle: `pid`, `start` and `log` (gen3 `_row` over `_rows`,
        /// `headless.py:33-44,93-97`). Like gen3, it scans the record files and matches the handle the
        /// record NAMES; a file that will not read or decode is skipped, and a handle no readable record
        /// names is [`HostError::NotFound`]. Unlike [`PaneHost::list`], the record is read whole, so
        /// `tail` and `stop` act on the log path, pid and start time the display row does not carry.
        fn record(&self, handle: &str) -> Result<Record, HostError> {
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
                let Ok(bytes) = fleetd_infra::fs::read_regular(&entry.path()) else { continue };
                let Ok(value) = fleetd_infra::json::decode::<serde_json::Value>(&bytes) else { continue };
                if value.get("handle").and_then(serde_json::Value::as_str) != Some(handle) {
                    continue;
                }
                let bad = || {
                    HostError::unreadable(format!("headless pane record {handle} is unreadable"))
                };
                let pid = value.get("pid").and_then(serde_json::Value::as_i64).ok_or_else(bad)?;
                let log = value.get("log").and_then(serde_json::Value::as_str).ok_or_else(bad)?;
                // `start` is absent when the record stored null; `stop` requires positive recorded
                // start-time identity and refuses to signal when `start` is `None`.
                return Ok(Record {
                    pid,
                    start: value.get("start").and_then(serde_json::Value::as_i64),
                    log: std::path::PathBuf::from(log),
                });
            }
            Err(HostError::not_found(format!("no pane {handle}")))
        }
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
                if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let bytes = match fleetd_infra::fs::read_regular(&entry.path()) {
                    Ok(bytes) => bytes,
                    Err(_) => continue, // a row that would not read is skipped from the display list only
                };
                let Ok(record) = fleetd_infra::json::decode::<serde_json::Value>(&bytes) else {
                    continue;
                };
                let handle = record.get("handle").and_then(|v| v.as_str()).unwrap_or_default();
                let pid = record.get("pid").and_then(|v| v.as_i64());
                let start = record.get("start").and_then(|v| v.as_i64());
                let alive = match (pid, start) {
                    (Some(pid), Some(start)) => self.starttime(pid).map_err(|why| HostError::unreadable(format!("headless pane {handle}: {why}, so whether it is alive is UNKNOWN")))? == Some(start),
                    _ => false,
                };
                let quiet = record
                    .get("log")
                    .and_then(|v| v.as_str())
                    .and_then(|log| std::fs::metadata(log).ok())
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|at| now - at.as_secs_f64())
                    .filter(|age| *age >= 0.0);
                rows.push(Pane {
                    handle: handle.to_owned(),
                    title: record.get("title").and_then(|v| v.as_str()).map(str::to_owned),
                    cwd: record.get("cwd").and_then(|v| v.as_str()).map(str::to_owned),
                    alive,
                    last_output_s: quiet,
                    ..Pane::default()
                });
            }
            rows.sort_by(|a, b| a.handle.cmp(&b.handle));
            Ok(rows)
        }

        fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
            // Complete custody: a malformed record refuses, never skips (gen3 `headless.py:57-78`).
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

        fn start(&self, start: &Start) -> Result<String, HostError> {
            // gen3 `Headless.start` (`headless.py:80-91`): make the root private, mint the handle, append
            // one log file per pane, spawn `/bin/sh -c <line>` in its own process group with stdin closed
            // and both streams going to that log, reap it (a pane is this process's child), then write the
            // record the next process reads.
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
            let errs = out.try_clone().map_err(|err| {
                HostError::unreadable(format!("headless log {} not shared: {err}", log.display()))
            })?;
            let mut cmd = std::process::Command::new(SHELL);
            cmd.arg("-c")
                .arg(&start.line)
                .current_dir(&start.cwd)
                .stdin(std::process::Stdio::null())
                .stdout(out)
                .stderr(errs)
                // gen3 `start_new_session=True` (`headless.py:86`). `process_group(0)` makes the child its
                // own group leader, which is what `killpg(pid)` in `stop` addresses; it stays in this
                // session (the crate forbids the `unsafe` `setsid` pre-exec hook), so a session-wide
                // signal still reaches a pane. The group, which `stop` and the PID guard use, is exact.
                .process_group(0);
            let mut child = cmd.spawn().map_err(|err| {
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
            // gen3 `threading.Thread(target=child.wait, name="pane-reap")` (`headless.py:87`): the pane is
            // this process's child, so its exit stays a zombie until reaped.
            let _ = std::thread::Builder::new()
                .name("pane-reap".to_owned())
                .spawn(move || {
                    let _ = child.wait();
                });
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
            let all = py_splitlines(&text);
            let start = if lines == 0 { 0 } else { all.len().saturating_sub(lines) };
            Ok(all[start..].join("\n"))
        }

        fn send(&self, handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> {
            // gen3 `Headless.send` (`headless.py:106-108`) looks the pane up first, so an unknown handle is
            // `no pane`; only a pane that exists is refused. THE SEAM'S HONESTY: a headless pane reads no typed input.
            self.record(handle)?;
            Err(HostError::refused(format!(
                "a headless pane reads no typed input: its stdin is closed at start, so {handle} takes no send"
            )))
        }

        fn stop(&self, handle: &str) -> Result<(), HostError> {
            // Require positive recorded identity (never treat `(None, None)` as equality) and hold a
            // kernel `pidfd` across `/proc/<pid>/stat` verification into `pidfd_send_signal` with
            // `PIDFD_SIGNAL_PROCESS_GROUP`, so no numeric PID/PGID is signaled and PID reuse cannot
            // retarget the signal.
            let record = self.record(handle)?;
            // gen3 `Headless.stop` (`headless.py:110-113`): read the pid's start time first, through this host's
            // stat seam, and fail closed: an unreadable stat is UNKNOWN (no signal, an error), never a gone pane; a
            // pid that is gone or carries another start time is not this pane, so there is nothing to stop.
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

/// `which(1)`: the absolute path of `exe` on `PATH`, or `None`.
pub(crate) fn which(exe: &str) -> Option<std::path::PathBuf> {
    crate::host::which_on(std::env::var_os("PATH").as_deref(), exe)
}

/// The impure half of [`which`], split so a test can pass a PATH without touching the process's own.
pub(crate) fn which_on(path: Option<&std::ffi::OsStr>, exe: &str) -> Option<std::path::PathBuf> {
    let exe_path = std::path::Path::new(exe);
    if exe_path.is_absolute() {
        return (exe_path.is_file()).then(|| exe_path.to_path_buf());
    }
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(exe))
        .find(|candidate| candidate.is_file())
}

/// `fleet seat key <seat> <key>`: type ONE named key into a seat's pane, never a control byte in the command's own text
/// (gen3 `fleetd/seats/keys.py`). The key is a NAME resolved to bytes here, after argv is parsed, so the command a shell
/// or an approval dialog sees is printable only. `esc` and `esc-esc` end or interrupt a turn: they go only through the
/// door that leaves the seat a note first, and this module never types them itself.
pub mod keys {
    use super::{HostError, PaneHost};

    /// The keys fleet may type by name, and the bytes each means: gen3's four (`keys.py:24-29` `KEYS`), then `up` and `down`,
    /// one row of a menu's cursor each, the bytes fleet's own answers press ([`crate::cliprompt`]).
    pub const KEYS: [(&str, &[u8]); 6] = [
        ("ctrl+b", b"\x02"), ("esc", b"\x1b"), ("esc-esc", b"\x1b\x1b"), ("enter", b"\r"),
        ("up", crate::cliprompt::UP.as_bytes()), ("down", crate::cliprompt::DOWN.as_bytes()),
    ];
    /// The names whose key ends or interrupts a turn (`keys.py:33` `TURN_ENDING`).
    pub const TURN_ENDING: [&str; 2] = ["esc", "esc-esc"];

    /// THE ONE NORMALIZER (`keys.name_of`, `keys.py:36-42`): stripped and case-folded, so a caller cannot spell a key
    /// past the turn-ending refusal (`ESC` resolving to 0x1b while the refusal read the raw word).
    pub fn name_of(name: &str) -> String {
        name.trim().to_lowercase()
    }

    /// The bytes `name` means, or None for a name the table does not hold, never a guessed key (`keys.py:45-47`).
    pub fn key_bytes(name: &str) -> Option<&'static [u8]> {
        let name = name_of(name);
        KEYS.iter().find(|(k, _)| *k == name).map(|(_, bytes)| *bytes)
    }

    /// Whether `name` ends or interrupts a turn, read through the same normalizer (`keys.py:50-52`).
    pub fn is_turn_ending(name: &str) -> bool {
        TURN_ENDING.contains(&name_of(name).as_str())
    }

    /// One byte, one character (`keys.text_of`, latin-1): 0x02 goes back on the wire as 0x02, never two UTF-8 bytes.
    pub fn text_of(data: &[u8]) -> String {
        data.iter().map(|b| char::from(*b)).collect()
    }

    /// Type raw key bytes into `handle` with no Enter appended (`keys.type_key`, `keys.py:61-64`): a key is the TUI's
    /// own input, not a line typed into a draft.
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

    /// A Claude Code pane whose input box swallows the first `swallow` Enters typed after a line, as a lead seat's
    /// did at 12-12 18:01:47Z: the line is drawn in the box, the Enter goes in, and the box still holds the line.
    #[derive(Default)]
    struct Pane2 {
        swallow: usize,
        boxless: bool,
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
    }

    const REACH: &str = "[from beacons] [reach] row 3ab85e5ea64f in #seats from seat-events, 309s past chat.reach_s and not yet seen: @seat-a SEAT DEAF IN ITS TURN: seat-b has read Working with no live listener since 2026-12-12T17:26:07Z -- stay reachable with the fleet-side typed wake and `fleet chat wait --seat seat-a`";

    fn typing(pane: &std::sync::Arc<Pane2>, dir: &std::path::Path) -> Typing {
        Typing { inner: Box::new(Shared(pane.clone())), global: dir.to_path_buf(), submit: Submit { settle_s: 0.001, enters: 1 }, questions: Vec::new() }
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
        assert_eq!(holds_line(&screen("\u{276f} [from beacons] [reach] row 3ab85e\n  5ea64f in #seats from"), REACH), Some(true), "a wrapped head");
        assert_eq!(holds_line(&screen("\u{276f} what does the owner think of this"), REACH), Some(false), "a person's text");
        assert_eq!(holds_line(&screen("\u{276f} [Pasted text #2 +14 lines]"), REACH), Some(true), "the harness's paste placeholder");
        assert_eq!(holds_line("\u{276f} no rule above", REACH), None, "no framed box");
        // pi (fleet-rebuild-qwen, 12-12 18:52Z): its box is two rules over its footer, the typed rows between them.
        let pi = |body: &str| format!("pi output\n{rule}\n{body}\n{rule}\n~/dev/akapug (lane)\n\u{2191}59M \u{2193}327k 72.6%/216k (auto)  qwen3");
        assert_eq!(holds_line(&pi("[from beacons] [reach] row 3ab85e5ea64f in\n#seats from seat-events"), REACH), Some(true), "a pi box holding the line");
        assert_eq!(holds_line(&format!("pi output\n{rule}\n{rule}\n~/dev\n\u{2191}59M \u{2193}327k 72.6%/216k (auto)  qwen3"), REACH), Some(false), "an empty pi box");
        assert_eq!(holds_line(&pi("his own words"), REACH), Some(false), "a pi box holding a person's words");
    }

    /// A pane at `screen` that records every key, its input box read as `drafts` in turn (the last one stands).
    struct Page {
        screen: &'static str,
        drafts: std::sync::Mutex<Vec<&'static str>>,
        keys: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl PaneHost for Page {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(self.screen.to_owned()) }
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
            match key {
                "seats.submit_settle_s" => Ok(serde_json::json!(0)),
                _ => crate::duty::shipped_defaults().get(key).cloned().ok_or_else(|| format!("{key} is not set")),
            }
        }
        fn typed_record(&self) -> Option<std::path::PathBuf> { Some(self.0.clone()) }
    }

    /// THE GUARD (12-15 05:19Z-05:37Z): the account switch left four Claude seats at "This session belongs to another account",
    /// and fleet typed its lines into them: each Enter took the option under the cursor ("Exit Claude Code" first). A send
    /// into a pane at its CLI's own question writes zero bytes, through every door: the gated line, the notice-and-stash box
    /// a person at the pane gets, the raw send, one key, and the conditional send.
    #[test]
    fn a_send_into_a_pane_at_its_clis_question_writes_zero_bytes() {
        use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_ACCOUNT_COPY, CLAUDE_TRUST, CLAUDE_TRUST_NARROW};
        let dir = std::env::temp_dir().join(format!("typing-asking-{}", std::process::id()));
        for (page, question) in [(CLAUDE_ACCOUNT, "This session belongs to another account"), (CLAUDE_ACCOUNT_COPY, "Go Back"),
            (CLAUDE_TRUST, "Quick safety check"), (CLAUDE_TRUST_NARROW, "Quick safety check"), (crate::cliprompt::GROK_PERMISSION, "Yes, proceed")] {
            for drafts in [vec![""], vec!["", "h", "he"]] {
                let _ = std::fs::remove_dir_all(&dir);
                let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let pane = Page { screen: page, drafts: std::sync::Mutex::new(drafts.clone()), keys: keys.clone() };
                let host = Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone()));
                let gated = Gated::new(&host, None, Some(300.0), 1.0).with_harness(Some("claude-native"));
                let clock = std::cell::Cell::new(0.0);
                let mut sleep = |s: f64| clock.set(clock.get() + s);
                let mut now = || clock.get();
                let mut clock = BoxClock { sleep: &mut sleep, now: &mut now };
                let line = gated.type_into_bounded("seat-x", "p", REACH, None, &mut clock, None);
                let (send, key, fold) = (host.send("p", REACH, true), keys::type_key(&host, "p", b"\x1b"), host.send_fold_input("p", 1, "", REACH, true));
                assert_eq!(*keys.lock().unwrap(), Vec::<String>::new(), "{question}: a send went into the question ({drafts:?})");
                assert!(matches!(&line, Typed::Held { why, .. } if why.contains(question)), "the line stays owed, the question named: {line:?}");
                for said in [send.map(|()| true), key.map(|()| true), fold] {
                    assert!(said.as_ref().is_err_and(|e| e.to_string().contains(question)), "{question}: {said:?}");
                }
                assert!(!fleetd_infra::panetyped::path(&dir).exists(), "a line that was not typed is not recorded as typed");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A question already answered stays in the rows above its CLI's input box, and a quoted one is prose: both are typed into.
    #[test]
    fn a_question_above_the_input_box_holds_no_line() {
        use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_BOX, CLAUDE_TRUST};
        let dir = std::env::temp_dir().join(format!("typing-answered-{}", std::process::id()));
        for above in [CLAUDE_ACCOUNT, CLAUDE_TRUST, "the pane said \"This session belongs to another account\" twice\n"] {
            let screen: &'static str = Box::leak(format!("{above}{CLAUDE_BOX}").into_boxed_str());
            let keys = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let pane = Page { screen, drafts: std::sync::Mutex::new(vec![""]), keys: keys.clone() };
            Typing::over(Box::new(pane), dir.clone(), &Shipped(dir.clone())).send("p", "go on", true).unwrap();
            assert_eq!(*keys.lock().unwrap(), vec!["\"go on\" enter=true".to_owned()], "{above}");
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
            let gated = Gated::new(&host, None, Some(300.0), 1.0).with_harness(Some("vendor-cli"));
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
        let g = Gated::new(&orca_modal, None, Some(300.0), 1.0).with_harness(Some("vendor-cli")).with_owner_prompt(None, 1000.0);
        assert_eq!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Sent);
        assert_eq!(*orca_modal.sent.lock().unwrap(), vec![("1".to_owned(), false)]);

        // 2. Tmux modal dialog: cursor sits on a menu row, stationary across settle -> sends raw keys, enter=false.
        let tmux_modal = DialogHost::new(false, vec![Some(Ok(("\u{2503} 2 (\u{25cf}) Yes, proceed".to_owned(), DraftState::String)))]);
        let g = Gated::new(&tmux_modal, None, Some(300.0), 1.0).with_harness(Some("vendor-cli")).with_owner_prompt(None, 1000.0);
        assert_eq!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Sent);
        assert_eq!(*tmux_modal.sent.lock().unwrap(), vec![("1".to_owned(), false)]);

        // 3. Held seat -> Typed::Held, never sends.
        let held_host = DialogHost::new(true, vec![Some(Ok((String::new(), DraftState::Missing)))]);
        let held = HeldSeat;
        let g = Gated::new(&held_host, Some(&held), Some(300.0), 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Held { .. }));
        assert!(held_host.sent.lock().unwrap().is_empty());

        // 4. Owner prompted recently -> Typed::Present, never sends.
        let recent_host = DialogHost::new(true, vec![Some(Ok((String::new(), DraftState::Missing)))]);
        let g = Gated::new(&recent_host, None, Some(300.0), 0.0).with_harness(Some("vendor-cli")).with_owner_prompt(Some(950.0), 1000.0);
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Present(_)));
        assert!(recent_host.sent.lock().unwrap().is_empty());

        // 5. Screen/cursor moving during settle -> Typed::Present, never sends.
        let moving_host = DialogHost::new(
            false,
            vec![
                Some(Ok(("\u{2503} 1 (\u{25cf}) Yes".to_owned(), DraftState::String))),
                Some(Ok(("\u{2503} 2 (\u{25cf}) Yes, proceed".to_owned(), DraftState::String))),
            ],
        );
        let g = Gated::new(&moving_host, None, Some(300.0), 1.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Present(_)));
        assert!(moving_host.sent.lock().unwrap().is_empty());

        // 6. Orca pane with non-empty composer draft -> Typed::Refused, never sends.
        let draft_host = DialogHost::new(true, vec![Some(Ok(("half typed".to_owned(), DraftState::String)))]);
        let g = Gated::new(&draft_host, None, Some(300.0), 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Refused(ref w) if w.contains("holds text")));
        assert!(draft_host.sent.lock().unwrap().is_empty());

        // 7. Unreadable draft slot (transport error) -> fails closed Typed::Refused, never sends.
        let err_host = DialogHost::new(true, vec![Some(Err(HostError::unreadable("pane gone")))]);
        let g = Gated::new(&err_host, None, Some(300.0), 0.0).with_harness(Some("vendor-cli"));
        assert!(matches!(g.answer_into("grok", "h1", &one, 1.0, &mut noop), Typed::Refused(ref w) if w.contains("pane gone")));
        assert!(err_host.sent.lock().unwrap().is_empty());
    }
}
