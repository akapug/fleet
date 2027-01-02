//! THE GRAMMAR IS THE SHARED ONE. Every line of the message is judged, at column zero, by fleetd-infra attribution.rs
//! (`authoring_lines`), the reading the push-side authorship rung (rail_push.rs) and the seat-attribution shell rung share,
//! over `judge.attribution_marks` and `judge.attribution_models`. A line demoted to the body by prose after it
//! is judged like a trailer (the bytes reach GitHub either way); an indented line, or prose about the rule, is not.

use std::io::Write;
use std::path::Path;

use fleetd_infra::attribution::{authoring_lines, py_casefold, py_splitlines_ends};
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;

use super::git::Repo;

const TAG: &str = "[fab trailer]";

/// The owner's attribution settings the rung reads: (marks, models, mode), the words casefolded.
pub fn settings(global: &Path) -> (Vec<String>, Vec<String>, String) {
    let fab_home = fleetd_infra::fabhome::for_global(global);
    let fleet = Product::fleet(global, Some(&fab_home), Catalog::shipped_fleet_arc());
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
    let raw = match fleetd_infra::fs::read_regular(&repo.root.join(path)) {
        Ok(raw) => raw,
        Err(e) => {
            let _ = writeln!(err, "{TAG} WARNING: could not read {path} ({e}) — attribution NOT checked.");
            return 0;
        }
    };
    // The reading judged over is lossy (a rung that cannot read must not turn every commit into a refusal), so a byte that
    // is not UTF-8 reads as one replacement character. That reading is fine to judge; it is NOT fine to write back.
    let message = String::from_utf8_lossy(&raw).into_owned();
    let (marks, models, mode) = settings(&super::turned::estate(&std::env::current_exe().unwrap_or_default(), global));
    let mut judged = Vec::new();
    let verdict = judge(&message, &marks, &models, &mode, &mut judged);
    if verdict == 0 {
        // Clean, mode off (judge said nothing), or mode warn (judge's WARNING words are what it means).
        let _ = err.write_all(&judged);
        return 0;
    }
    if super::turned::down(global, "trailer") {
        let _ = err.write_all(&judged);
        return verdict;
    }
    if std::str::from_utf8(&raw).is_err() {
        let _ = err.write_all(&judged);
        return verdict;
    }
    let outcome = strip(&repo.root.join(path), &raw, &message, &marks, &models, err);
    if outcome != 0 {
        // The commit is refused for real: say judge's words too (strip has already said its own reason).
        let _ = err.write_all(&judged);
    }
    outcome
}

/// Take the authoring lines out of `file`, say what was taken, and answer 0 so the commit goes on. Refuses (1, `judge`'s own
/// words) when the file cannot be written, when the message would be left empty, or when a second reading of what was
/// written still carries a hit: a line that survives its own removal is not one this rung knows how to take. `raw` is the
/// file's own bytes (valid UTF-8, the bytes `message` reads) and what is written back is `raw` with exactly the bytes of the
/// taken lines removed, so every other byte stands as the committer wrote it.
fn strip(file: &Path, raw: &[u8], message: &str, marks: &[String], models: &[String], err: &mut dyn Write) -> i32 {
    let taken = authoring_lines(message, marks, models);
    let hit = |n: usize| taken.iter().any(|(line, _)| *line == n + 1);
    let (mut cut, mut at) = (Vec::new(), 0usize);
    for (line, end) in py_splitlines_ends(message) {
        let span = at..at + line.len() + end.len();
        at = span.end;
        cut.push(span);
    }
    let kept: Vec<usize> = (0..cut.len()).filter(|n| !hit(*n)).collect();
    // The empty lines a removal leaves at the end go too: a message that ends in them commits with a tail git never reads.
    let end = kept.iter().rposition(|n| !message[cut[*n].clone()].trim().is_empty()).map_or(0, |last| last + 1);
    if end == 0 {
        let _ = writeln!(err, "{TAG} REFUSED: the message is only an AI AUTHORING LINE; nothing would be left to commit.");
        return 1;
    }
    let mut written = Vec::with_capacity(raw.len());
    for n in &kept[..end] {
        written.extend_from_slice(&raw[cut[*n].clone()]);
    }
    if let Err(e) = std::fs::write(file, &written) {
        let _ = writeln!(err, "{TAG} REFUSED: the message file could not be written ({e}); the line is still there.");
        return 1;
    }
    // fail-closed: what git reads next is what this rung wrote, so read it back and judge that.
    let reread = match fleetd_infra::fs::read_regular(file) {
        Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: the written message could not be read back ({e}).");
            return 1;
        }
    };
    let left = authoring_lines(&reread, marks, models);
    if !left.is_empty() {
        let why = left.iter().map(|(n, line)| format!("line {n}: {line}")).collect::<Vec<_>>().join("; ");
        let _ = writeln!(err, "{TAG} REFUSED: the message still carries an AI AUTHORING LINE after the line was taken out ({why}).");
        return 1;
    }
    for (n, line) in &taken {
        let _ = writeln!(err, "{TAG} taken out of the message: line {n}: {line}");
    }
    let _ = writeln!(err, "{TAG} the commit goes on");
    0
}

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
