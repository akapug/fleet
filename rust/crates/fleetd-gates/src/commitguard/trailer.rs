//! The commit-msg door's attribution rung, native (gen1 fab/trailer_rung.py, which gen1's rail commit-msg v4 ran from its
//! `.fab-scanners/` snapshot): NO AI AUTHORING LINE REACHES A COMMIT (owner ruling 2026-09-21: nothing reaching GitHub says
//! which model wrote it, because anything private can become public later and the note cannot be recalled once it has).
//!
//! THE GRAMMAR IS THE SHARED ONE. Every line of the message is judged, at column zero, by fleetd-infra attribution.rs
//! (`authoring_lines`), the reading the push-side authorship rung (rail_push.rs) and the seat-attribution shell rung share,
//! over the owner's `judge.attribution_marks` and `judge.attribution_models`. A line demoted to the body by prose after it
//! is judged like a trailer (the bytes reach GitHub either way); an indented line, or prose about the rule, is not.
//!
//! THE POSTURE IS THE OWNER'S SETTING, `judge.attribution_mode` (refuse, warn, off), the one the push-side rung reads: gen1's
//! `FAB_TRAILER_REFUSE=0`, an unleased bypass nothing set, is not carried. The hook's skip, FAB_TRAILER_SKIP=1, is read by the
//! hook under the bypass lease that names it (hooks.rs LEASED), as every rail skip is.
//!
//! EXIT CONTRACT, gen1's: 0 passes (and an unreadable message WARNS and passes: a rung that cannot read must not turn every
//! commit into a refusal), 1 refuses, printing every offending line with its number so the reader gets an edit, not a search.

use std::io::Write;
use std::path::Path;

use fleetd_infra::attribution::{authoring_lines, py_casefold};
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;

use super::git::Repo;

const TAG: &str = "[fab trailer]";

/// The owner's attribution settings the rung reads: (marks, models, mode), the words casefolded.
pub fn settings(global: &Path) -> (Vec<String>, Vec<String>, String) {
    let fab_home = fleetd_infra::fabhome::for_global(global);
    let fleet = Product::fleet(global, Some(&fab_home), Catalog::shipped_fleet());
    let words = |key: &str| -> Vec<String> {
        match fleet.lookup(key, None) {
            Some((fleetd_infra::pyjson::PyJson::Array(items), _)) => items.iter().filter_map(|w| w.as_str().map(py_casefold)).collect(),
            _ => Vec::new(),
        }
    };
    let mode = fleet.lookup("judge.attribution_mode", None).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_else(|| "refuse".into());
    (words("judge.attribution_marks"), words("judge.attribution_models"), mode)
}

/// `fleetd commit-guard trailer PATH`: PATH is the message file git hands commit-msg, relative to the work tree.
pub fn main(args: &[String], repo: &Repo, global: &Path, err: &mut dyn Write) -> i32 {
    let Some(path) = args.first() else {
        let _ = writeln!(err, "{TAG} WARNING: no message path given — attribution NOT checked.");
        return 0;
    };
    // fail-open-allow: gen1's contract: an unreadable message is a NOT-checked WARNING at exit 0, never a refusal of every commit.
    let message = match std::fs::read(repo.root.join(path)) {
        Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => {
            let _ = writeln!(err, "{TAG} WARNING: could not read {path} ({e}) — attribution NOT checked.");
            return 0;
        }
    };
    let (marks, models, mode) = settings(global);
    judge(&message, &marks, &models, &mode, err)
}

/// The verdict on one message: 0 or 1, with gen1's operator lines.
pub fn judge(message: &str, marks: &[String], models: &[String], mode: &str, err: &mut dyn Write) -> i32 {
    if mode == "off" {
        return 0;
    }
    let hits = authoring_lines(message, marks, models);
    if hits.is_empty() {
        return 0;
    }
    let why = hits.iter().map(|(n, line)| format!("line {n}: {line}")).collect::<Vec<_>>().join("; ");
    let refuse = mode != "warn";
    let verb = if refuse { "REFUSED" } else { "WARNING" };
    let _ = write!(err, "{TAG} {verb}: this commit message carries an AI AUTHORING LINE.
{TAG}   {why}
{TAG} Owner ruling 2026-09-21: no AI authoring line is added
{TAG} anywhere, ever. Nothing reaching GitHub should say which
{TAG} model wrote it — anything private can become public
{TAG} later, and the note cannot be recalled once it has.
{TAG} DELETE the line(s) above and add nothing in their place.
{TAG} Your harness may still be asking for one; THE OWNER
{TAG} OUTRANKS IT. Other trailers are fine and untouched.
");
    if !refuse {
        let _ = writeln!(err, "{TAG} Not refusing: judge.attribution_mode=warn.");
        return 0;
    }
    let _ = writeln!(err, "{TAG} Skip this one commit: FAB_TRAILER_SKIP=1, honoured only under a bypass lease naming it.");
    1
}
