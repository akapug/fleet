//! A seat's pane comes up at a grid it can be read at, wherever Orca put it.
//!
//! Orca 1.4.316 sizes a new pty before any window draws it (`firstPaneSize`): the grid its pane's leaf last had,
//! else the grid a window last measured for the tab group, else 120x40. A window measures the group of a workspace
//! it does not show at a few columns, and a leaf keeps the grid its last pty had, so a seat started into a tab
//! nobody looks at came up 8 columns wide and stayed so: no window resizes a pane it does not draw, and the next
//! start in that leaf took the same grid. Its TUI drew one character a row, so the seat read "nothing new" to fleet
//! and was blank to its owner.
//!
//! The one size a caller can give a pty is `terminal.resizeForClient` (mode `mobile-fit`), and its reply names the grid
//! the pty had before. A pane narrower than `seats.orca_pane_min_cols` is left at Orca's own grid for a pane no window
//! measured; a wider one gets its own grid back at once (mode `restore`), so a pane a window sizes keeps that size.
//! Orca records the new grid as the leaf's, so the seat's next start in that leaf comes up at it. Nothing is focused or
//! switched: a window that later draws the pane shows Orca's fit banner, whose Fit gives it the window's own size.
//!
//! A running pane is shrunk the same way later: a window that measures the hidden group again resizes every pane in
//! it. So the live pass ([`PaneHost::fit_pane`]) fits a running seat's pane whose screen, the held read every look
//! shares, shows no row wider than `seats.orca_pane_min_cols`, on every pass that finds it so: a window takes a
//! pane back from fleet's fit and shrinks it again between two passes. What it found of a narrow pane, a fit Orca
//! refused included, it says once and again only when that changes ([`Look`]): one line in fleetd's log (`fleet:
//! pane fit: <seat>:...`), never one a pass.
//!
//! An act that must read what a pane shows it asks for the pane readable, whatever the live pass did
//! ([`PaneHost::tail_readable`]): a queued relaunch's `/exit` opened Claude Code's exit dialog in panes 12 and 13
//! columns wide, no reader knew the page, and three seats sat deaf at it.
//!
//! Neither sizes a pane a phone holds at its own width ([`Orca::phone_free`]): Orca keeps one fit a terminal, so fleet's
//! would take the phone's.

use super::samepane::Asked;
use super::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// What the live pass holds of a running pane it did not read wide, until it does.
#[derive(Default)]
struct Look {
    /// The looks it still leaves the pane alone, whose rows are short on a grid wide enough: to ask Orca for a pane's grid
    /// is to size it, which its program redraws for.
    leave: u32,
    /// Fleet fitted it and has not seen it wide since.
    fitted: bool,
    /// The answer last said ([`NotSized::same`]): the same one again is not said again.
    said: String,
}

/// Those panes, by this Orca's screen key and the handle, at most [`LOOKS_CAP`].
static LOOKS: Mutex<BTreeMap<(String, String), Look>> = Mutex::new(BTreeMap::new());
const LOOKS_CAP: usize = 1024;
/// How many looks a pane with short rows on a wide grid is left alone, unless it is seen wide before (an hour at the
/// shipped `seats.live_set_every_s`).
const SHORT_ROWS_LOOKS: u32 = 12;

/// Why a pane was not sized. `same` stays equal while the answer is the same one, however `words` tell it: a runtime
/// that does not answer times out, closes or sends a bad frame from one look to the next.
struct NotSized {
    same: String,
    words: String,
}

impl NotSized {
    fn new(same: &str, words: impl Into<String>) -> Self {
        NotSized { same: same.to_owned(), words: words.into() }
    }

    fn unreached() -> Self {
        Self::new("unreached", "Orca's runtime is not reachable from here to size it")
    }

    /// `what` Orca did not do, by what became of the request; an answer in `Answered` named nothing readable.
    fn asked(what: &str, asked: Asked) -> Self {
        match asked {
            Asked::Answered(_) => Self::new(what, what),
            Asked::Refused(why) => {
                let words = format!("{what} ({why})");
                NotSized { same: words.clone(), words }
            }
            Asked::Unknown(why) => Self::new("no answer", format!("{what} ({why})")),
            Asked::Unsent => Self::new("unreached", format!("{what} (its runtime was not reached)")),
        }
    }
}

impl std::fmt::Display for NotSized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words)
    }
}

/// Panes [`Orca::readable_within`] already fitted during the current narrow episode, with the fit words: one fit and
/// one redraw wait per narrow episode (cleared the instant the screen reads wide), so a stuck narrow pane never refits
/// or sleeps on every waker tick.
static READABLE_NARROW: Mutex<BTreeMap<(String, String), String>> = Mutex::new(BTreeMap::new());
const READABLE_NARROW_CAP: usize = 1024;

/// The widest row of a screen, in characters. Orca cuts each row's trailing spaces, so a pane drawn wide shows a wide row
/// (an input box's edge, a rule, a status line) and one drawn 8 columns wide shows none past 8.
pub(super) fn widest(screen: &str) -> usize {
    screen.lines().map(|row| row.chars().count()).max().unwrap_or(0)
}

/// The setting that names the narrowest pane a start leaves as Orca made it, and its shipped value: the one number the
/// seat-health pane sensor holds a pane too narrow to read to.
pub(super) use crate::health::MIN_COLS_KEY;
const MIN_COLS_DEFAULT: u64 = crate::health::MIN_COLS_DEFAULT as u64;
/// Orca's grid for a pane no window has measured (1.4.316 `firstPaneSize`'s last answer).
pub(super) const UNMEASURED: (u64, u64) = (120, 40);
/// How often a pane just fitted is read again until its program has drawn at the new width (bounded by `wait`).
const REDRAW_POLL: Duration = Duration::from_millis(250);
/// Who fleet says it is when it sizes a pane: Orca restores only the size its own client set.
const CLIENT: &str = "fleet-seats";

/// `seats.orca_pane_min_cols`: 0 fits nothing (the rollback).
pub(super) struct Fit {
    min_cols: u64,
}

impl Fit {
    pub(super) fn read(settings: &dyn Settings) -> Self {
        // A setting that does not read holds the shipped width.
        Fit { min_cols: settings.count(MIN_COLS_KEY).map_or(MIN_COLS_DEFAULT, |n| n.max(0) as u64) }
    }
}

impl Orca {
    /// Give a pane a start just made a readable grid when Orca made it too narrow ([`Fit`]). The words for the start's
    /// line when it was resized; a pane left as it was, or a resize Orca refused, says nothing and never fails the start.
    /// A pane a phone holds is the phone's, as [`Orca::refit`] and [`Orca::readable_within`] leave it ([`Orca::phone_free`]).
    pub(super) fn fit(&self, handle: &str) -> Option<String> {
        if self.fit.min_cols == 0 {
            return None;
        }
        self.phone_free(handle).and_then(|()| self.fitted(handle, false)).ok().flatten()
    }

    /// [`Orca::fit`], with a pane left at its own readable grid (Ok(None)) told from one that was not sized (Err: why).
    /// `running`: the pane may stand at the grid an earlier fit of fleet's gave it. Orca names that grid as the one before,
    /// and a restore would give the pane back the narrow one, so it is left as it is.
    fn fitted(&self, handle: &str, running: bool) -> Result<Option<String>, NotSized> {
        if self.fit.min_cols == 0 {
            return Ok(None);
        }
        let runtime = self.runtime().ok_or_else(NotSized::unreached)?;
        let (cols, rows) = UNMEASURED;
        let reply = match self.ask(&runtime, "terminal.resizeForClient", json!({"terminal": handle, "mode": "mobile-fit", "cols": cols, "rows": rows, "clientId": CLIENT})) {
            Asked::Answered(reply) => reply,
            not => return Err(NotSized::asked("Orca did not size it", not)),
        };
        let had = |key: &str| reply.get("terminal").and_then(|t| t.get(key)).and_then(Value::as_u64);
        Ok(match (had("previousCols"), had("previousRows")) {
            (Some(was), Some(high)) if running && (was, high) == UNMEASURED && was >= self.fit.min_cols => None,
            (Some(was), Some(_)) if was >= self.fit.min_cols => {
                let _ = self.ask(&runtime, "terminal.resizeForClient", json!({"terminal": handle, "mode": "restore", "clientId": CLIENT}));
                None
            }
            (Some(was), Some(high)) => Some(format!("its pane was {was}x{high}, under {MIN_COLS_KEY} {}: fleet set it to {cols}x{rows}", self.fit.min_cols)),
            _ => Some(format!("its pane's grid before was not named: fleet set it to {cols}x{rows}")),
        })
    }

    /// The pane's screen read now, for an act that must read what it shows: one with no row `seats.orca_pane_min_cols`
    /// wide is fitted ([`Orca::fitted`]) and read again once its program has drawn at the new width (up to
    /// [`READABLE_WAIT`]). A pane whose own grid is wide enough reads as it is, however short its rows.
    pub(super) fn readable(&self, handle: &str, lines: usize) -> Result<Readable, HostError> {
        self.readable_within(handle, lines, READABLE_WAIT)
    }

    /// [`Orca::readable`], bounding the redraw wait to `wait` wall-clock time and fitting at most once per narrow
    /// episode (`READABLE_NARROW`), cleared the instant the screen reads wide again.
    pub(super) fn readable_within(&self, handle: &str, lines: usize, wait: Duration) -> Result<Readable, HostError> {
        let narrow = |screen: &str| (widest(screen) as u64) < self.fit.min_cols;
        let mut read = Readable::as_is(self.tail(handle, lines)?);
        let key = (self.screen_key(), handle.to_owned());
        if !narrow(&read.screen) {
            READABLE_NARROW.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
            return Ok(read);
        }
        // No width is named: it moves with what the program draws, and a queue held by this says it once.
        let says = format!("its pane {handle} is too narrow to read (no row as wide as {MIN_COLS_KEY} {})", self.fit.min_cols);
        if let Some(said) = READABLE_NARROW.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned() {
            read.narrow = Some(format!("{says}: {said}, and its program has not drawn at that width yet"));
            return Ok(read);
        }
        match self.phone_free(handle).and_then(|()| self.fitted(handle, true)) {
            Ok(None) => {}
            Err(why) => read.narrow = Some(format!("{says}, and {why}")),
            Ok(Some(said)) => {
                let deadline = Instant::now() + wait;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    std::thread::sleep(REDRAW_POLL.min(left));
                    read.screen = self.tail(handle, lines)?;
                    if !narrow(&read.screen) {
                        read.fitted = Some(said);
                        return Ok(read);
                    }
                }
                let mut held = READABLE_NARROW.lock().unwrap_or_else(PoisonError::into_inner);
                if held.len() >= READABLE_NARROW_CAP {
                    held.clear();
                }
                held.insert(key, said.clone());
                read.narrow = Some(format!("{says}: {said}, and its program has not drawn at that width yet"));
            }
        }
        Ok(read)
    }

    /// The live pass's fit of a running pane ([`Fit`]): its held screen read, and when no row of it is wider than
    /// `seats.orca_pane_min_cols`, fitted, again on each pass that finds it so (`seats.live_set_every_s` apart). A pane
    /// whose grid is wide enough all the same is left alone for [`SHORT_ROWS_LOOKS`]. A screen that does not read fits
    /// nothing. -> what this look found, when it is not what the look before it found ([`Look`]).
    pub(super) fn refit(&self, handle: &str) -> Option<String> {
        if self.fit.min_cols == 0 {
            return None;
        }
        let key = (self.screen_key(), handle.to_owned());
        let held = || LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
        let wide = match self.tail_held(handle, SUBMIT_TAIL_LINES) {
            Ok(screen) => widest(&screen),
            Err(why) => return say(&mut held(), key, "unread", format!("its pane's screen did not read ({why}), so its width is not known")),
        };
        if wide as u64 > self.fit.min_cols {
            return held().remove(&key).map(|_| format!("its pane reads wide enough (widest row {wide} columns)"));
        }
        let mut before = false;
        if let Some(look) = held().get_mut(&key) {
            if look.leave > 0 {
                look.leave -= 1;
                return None;
            }
            before = look.fitted;
        }
        let reads = format!("reads narrow (widest row {wide} columns, {MIN_COLS_KEY} {})", self.fit.min_cols);
        // A pane a phone holds is the phone's; one it lets go still narrow is fitted on the next look.
        let sized = self.phone_free(handle).and_then(|()| self.fitted(handle, true));
        let mut looks = held();
        match sized {
            Err(why) => say(&mut looks, key, &why.same, format!("its pane {reads}, and {why}")),
            Ok(Some(did)) => {
                let line = if before { format!("{did}; it still {reads} after the fit before") } else { did };
                let said = say(&mut looks, key.clone(), if before { "still" } else { "fitted" }, line);
                looks.entry(key).or_default().fitted = true;
                said
            }
            Ok(None) => {
                let (same, still) = if before { ("still", "still ") } else { ("short", "") };
                let after = if before { " after fleet fitted it" } else { "" };
                let said = say(&mut looks, key.clone(), same, format!("its pane {still}{reads}{after}; its grid is wide enough and is left as it is"));
                looks.entry(key).or_default().leave = SHORT_ROWS_LOOKS;
                said
            }
        }
    }

    /// Err, and why, unless Orca says no phone looks at this pane; an answer that does not read is no proof, and the next
    /// look asks again. Every Orca read that can size a pane answers this too (1.4.310, 1.4.312, 1.4.316).
    fn phone_free(&self, handle: &str) -> Result<(), NotSized> {
        let runtime = self.runtime().ok_or_else(NotSized::unreached)?;
        match self.ask(&runtime, "terminal.getDisplayMode", json!({"terminal": handle})) {
            Asked::Answered(mode) if mode.get("isPhoneFitted") == Some(&Value::Bool(false)) => Ok(()),
            Asked::Answered(mode) if mode.get("isPhoneFitted") == Some(&Value::Bool(true)) => Err(NotSized::new("phone", "a phone holds it at its own width, which is left to it")),
            not => Err(NotSized::asked("Orca did not say whether a phone holds it", not)),
        }
    }
}

/// `line`, unless the last one said of this pane was the `same` answer. A full map starts over: each pane it held may be
/// said, and asked for its grid, once more.
fn say(looks: &mut BTreeMap<(String, String), Look>, key: (String, String), same: &str, line: String) -> Option<String> {
    if looks.len() >= LOOKS_CAP && !looks.contains_key(&key) {
        looks.clear();
    }
    let look = looks.entry(key).or_default();
    if look.said == same {
        return None;
    }
    look.said = same.to_owned();
    Some(line)
}
