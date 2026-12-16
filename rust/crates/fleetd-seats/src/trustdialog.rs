//! task/13623 part (c) — a seat whose pane sits at Claude Code's folder-trust dialog is DEAF, and the start must say so.
//!
//! THE INCIDENT (12-06 3:20-3:36pm PT): a seat relaunched onto a `pug@` Team home sat ~16 min DEAF at "Do you trust the
//! files in this folder?", because that home had never trusted the seat's repository, until a human clicked it. Nothing
//! failed and nothing said why: the seat simply produced no turn.
//!
//! THE RULE, as the seats expert ruled it: **refuse**. The seat is dead in the dialog either way, so the honest answer
//! is a start verdict that fails, naming the seat, the home and the dialog. Three things it must NOT do: kill the pane,
//! kill the process, or claim the start succeeded. A person can still walk up and accept the dialog.
//!
//! The pattern is a SETTING (`seats.trust_dialog_regex`, gen5-first: gen3 has no such guard), read through the same
//! `Settings` seam every other seat knob uses, with the dialog's own heading as the shipped default. An empty value
//! turns the guard off — the rollback, as `seats.wall_continue_line` empties to one.

use crate::recipe::{Lookup, Settings};
use serde_json::Value;

/// The pattern setting. gen5-first (task/13623): gen3 has no trust-dialog guard.
pub const TRUST_DIALOG_KEY: &str = "seats.trust_dialog_regex";

/// The shipped default: Claude Code's own heading for the dialog. Matched case-insensitively against the pane's tail,
/// because the box draws it inside a bordered panel with the heading on its own line.
pub const TRUST_DIALOG_DEFAULT: &str = "Do you trust the files in this folder";

/// The words a refusal carries, so a reader (and `fleet seat state`) names the same thing the start said.
pub const TRUST_DIALOG_REASON: &str = "Claude Code folder-trust dialog";

/// The pattern `settings` names, or the shipped default when the key is absent or not a string. `None` means the guard
/// is OFF (an empty string), which is the rollback.
pub fn pattern(settings: &dyn Settings) -> Option<String> {
    match settings.setting(TRUST_DIALOG_KEY) {
        Lookup::Value(Value::String(s)) if s.trim().is_empty() => None,
        Lookup::Value(Value::String(s)) => Some(s),
        _ => Some(TRUST_DIALOG_DEFAULT.to_owned()),
    }
}

/// Bottom screen window inspected for an active trust dialog (non-blank lines).
const DIALOG_TAIL_LINES: usize = 30;

/// Whether `tail` shows an active trust dialog under `pattern` in its bottom screen window.
///
/// Strips ANSI CSI/SGR escapes and inspects only the last [`DIALOG_TAIL_LINES`] non-blank lines, so
/// an accepted or quoted dialog higher in scrollback cannot stick a live seat in `Cut off`.
pub fn shows_dialog(tail: &str, pattern: &str) -> bool {
    let needle = pattern.trim().to_lowercase();
    if needle.is_empty() { return false; }
    tail.lines()
        .rev()
        .map(crate::health::strip_ansi)
        .filter(|l| !l.trim().is_empty())
        .take(DIALOG_TAIL_LINES)
        .any(|l| l.to_lowercase().contains(&needle))
}

/// The refusal line a start answers when its pane is sitting at the dialog: the seat, the home it starts from, and the
/// dialog's name. The pane and process are left alone — a person can still accept it.
pub fn refusal(seat: &str, home: &str) -> String {
    format!(
        "fleet seat start: REFUSED - {seat} is sitting at the {TRUST_DIALOG_REASON} (its config home {home} does not \
         trust the folder it starts in), so it will not answer until a person accepts it. The pane and process are left \
         running; accept the dialog there, or rehome the seat onto a home that trusts its repository \
         (`fleet seat rehome {seat} --config-home DIR`)"
    )
}
