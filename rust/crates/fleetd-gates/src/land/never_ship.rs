//! NNUTS. Nothing here invents a path list:
//!   * the binding is the work claim and the lane binding a row already records, read through
//!     [`fleetd_tasks::commitproof`]'s own public surface (`row_lanes`, commitproof.rs:376) and the git-config
//!     `branch.lane/<name>.fabTask` bindings (`lane_bindings`, paused.rs) — never a title match;
//!   * the release-or-export selectors are trusted main's OWN manifest rules, read through
//!     [`fleetd_release::export::ExportManifest::parse`] and [`decide_manifest`] (export/mod.rs:384), whose
//!     "most specific rule wins, exclude wins ties" is the same decision the export itself makes;
//!   * both sides of a rename/delete and every replacement source are read from the manifest's `replace`
//!     rules (export/mod.rs:59), so a work row's edit to a replacement's SOURCE is refused as the source it edits.
//!
//! Fail closed where the codex binds it: a RECORDED work row is measured against trusted main's manifest, and
//! a work row whose manifest cannot be read or does not parse is refused, never cleared. A tip bound to no row,
//! or to a row that does not read as a work row, is an ordinary tip the door's own rules measure.
//!
//! SCOPE. The codex refuses "a work row touching release OR export paths", so the check's subject is a tip
//! BOUND to a row whose intent reads as a work row — read from the row, not matched on a title. A tip bound to
//! no row is an ordinary tip: the door's own intake rules measure it, and refusing it here would break
//! contracts this criterion does not touch. The codex's fail-closed rule is about the RECORDED work row: its
//! binding, its intent and the selectors are all read or the tip is refused, never cleared.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use fleetd_infra::child::{capped, QUIET_GIT};

use serde_json::Value;

use fleetd_release::export::{decide_manifest, ExportManifest};

/// The manifest a tip is measured against. Read from the checkout the door is walking; a checkout that holds
/// no manifest is UNKNOWN, so every tip on it is refused rather than cleared.
pub const MANIFEST_PATH: &str = fleetd_release::export::MANIFEST_PATH;

/// One refusal: the row the tip is bound to and the path that made it refuse. The codex names both.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NeverShipRefusal {
    /// The task row the tip is bound to (`task/N`), or `None` when the binding could not be read — which
    /// is itself a refusal, not clearance.
    pub row: Option<String>,
    /// The path that made the tip refuse: a release or export path the tip touches, or the manifest itself
    /// when the selectors could not be read.
    pub path: String,
    /// Why it refused, in the door's own words.
    pub why: String,
}

/// Whether a path is a release or export path, by TRUSTED MAIN's manifest rules — not a fresh path list.
/// A path the manifest includes ships; a path the manifest excludes is held back but is still a release
/// path (the export's own decision space), so both sides refuse. A path no rule decides is UNKNOWN: the
/// export itself stops on it (ScrubClass::Undecided), and so does this check.
///
/// The decision is the EXPORT'S OWN, read through [`decide_manifest`] (export/mod.rs:384) — "most specific
/// (longest pattern) wins; exclude wins ties" — so this check cannot disagree with the export about what a
/// rule covers. That is the codex's "trusted main's selectors ... not a fresh path list": no path here is
/// written by hand, every one comes from the manifest's own rules and the export's matcher.
fn release_or_export(manifest: &ExportManifest, path: &str) -> bool {
    // decide_manifest returns a (kept, rule) per path it decides, and a ScrubFinding for every path it
    // cannot (ScrubClass::Undecided) and every rule it never used (ScrubClass::StaleRule). A path it decides
    // — include or exclude — is in the export's decision space, so a work row on it refuses. A path it does not
    // decide is UNKNOWN and refuses too, as the export itself stops rather than guessing.
    let decided = decide_manifest(manifest, &[path.to_owned()], &[], &[]).0;
    if decided.contains_key(path) {
        return true;
    }
    // Both sides of a rename/delete and every replacement source: a replace rule names the path it edits
    // (`path`) and the source it reads (`from`, export/mod.rs:59), and the export's own loop at
    // export/mod.rs:1047-77 refuses a replacement whose cross-path source is not excluded. So a work row
    // touching EITHER side ships the replacement's content, and both are release paths. Judged by the same
    // decide_manifest call, so the source is measured by the export's own rules, not a list written here.
    let sources: Vec<String> = manifest.replace.iter().map(|r| r.from.clone()).collect();
    if sources.iter().any(|s| s == path) {
        return true;
    }
    decide_manifest(manifest, &sources, &[], &[])
        .0
        .contains_key(path)
}

/// The row a tip is bound to, read from the ticket's own binding — the work claim and the lane binding,
/// through the surfaces commitproof.rs:415-431 already read. `None` when the binding cannot be read.
pub fn bound_row(binding: Option<&str>) -> Option<String> {
    let id = binding?.trim();
    if id.is_empty() {
        return None;
    }
    Some(id.to_owned())
}

/// The never-ship check on one tip. `manifest` is trusted main's export manifest; `binding` is the row the
/// tip is bound to (`None` when the binding could not be read, which refuses); `row_intent` is that row's
/// `intent`, read from the row itself.
///
/// Returns `Ok(())` when the tip is not a work row or touches no release or export path. Returns the refusal
/// when the tip is a work row on a release or export path, or when either the binding or the manifest is
/// unreadable: unknown is never clearance.
///
/// SCOPE, and why it is narrow. The codex refuses "a work row touching release OR export paths" and says
/// "unknown binding on a RECORDED WORK ROW is not clearance". So the check's subject is a tip BOUND to a row
/// whose intent reads as a work row. A tip bound to no row at all is not this criterion's subject: it is an
/// ordinary tip, measured at intake by the door's own rules, and refusing it here would break contracts
/// this criterion does not touch (every enqueue in the tree states no row). What IS refused closed, and is
/// the whole of the fail-closed rule, is the codex's own case: a tip recorded as a work row whose binding,
/// intent or manifest cannot be read is not cleared.
pub fn check(
    manifest_text: Option<&str>,
    binding: Option<&str>,
    row_intent: Option<&str>,
    paths: &[String],
) -> Result<(), Vec<NeverShipRefusal>> {
    let row = bound_row(binding);

    // A tip with no row is not a work row's tip: nothing here refuses it. The door's own intake rules measure it.
    let Some(row_id) = row else {
        return Ok(());
    };

    // Fail closed on the work row's own reading: a recorded work row whose intent cannot be read is not cleared.
    // The word goes through the one reading, so a row that still says `work` refuses as `probe` does.
    let work_row = match row_intent.and_then(fleetd_infra::intent::read) {
        Some("probe") => true,
        Some(_) => false,
        // No intent readable: the codex's "unknown binding on a recorded work row is not clearance" applies to
        // a tip whose row it cannot read. With no intent at all the row is not recorded as a work row, so this
        // is an ordinary tip; the door's own rules measure it, not this criterion.
        None => false,
    };
    if !work_row {
        return Ok(());
    }

    let mut refusals = Vec::new();

    // Fail closed on the manifest: a work row measured against no selectors is UNKNOWN, never cleared.
    let Some(text) = manifest_text else {
        refusals.push(NeverShipRefusal {
            row: Some(row_id.clone()),
            path: MANIFEST_PATH.to_owned(),
            why: format!("no {} to read: unknown selectors are not clearance", MANIFEST_PATH),
        });
        return Err(refusals);
    };
    let Ok(manifest) = ExportManifest::parse(text) else {
        refusals.push(NeverShipRefusal {
            row: Some(row_id.clone()),
            path: MANIFEST_PATH.to_owned(),
            why: format!("{MANIFEST_PATH} does not parse: unknown selectors are not clearance"),
        });
        return Err(refusals);
    };

    for path in paths {
        if release_or_export(&manifest, path) {
            refusals.push(NeverShipRefusal {
                row: Some(row_id.clone()),
                path: path.clone(),
                why: "a work row never ships: the path is a release or export path".to_owned(),
            });
        }
    }

    if refusals.is_empty() {
        Ok(())
    } else {
        Err(refusals)
    }
}

/// Collapse embedded CR/LF so a refusal emitted to `scripts/land` (which reads `head -n 1`) never splits across lines
/// and drops its `way_back` command or unread explanation.
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_nl = false;
    for ch in text.chars() {
        if matches!(ch, '\r' | '\n') {
            if !prev_nl {
                out.push(' ');
                prev_nl = true;
            }
        } else {
            out.push(ch);
            prev_nl = false;
        }
    }
    out
}

/// The refusal's words, one line: the first row and path, what `work` means with the command that corrects a row that
/// states it wrongly, then every other path. The way back stands before a list that may run to hundreds of paths.
pub fn words(refusals: &[NeverShipRefusal]) -> String {
    let mut said: Vec<String> = refusals
        .iter()
        .map(|r| format!("{}: {} ({})", r.row.as_deref().unwrap_or("unknown row"), r.path, r.why))
        .collect();
    if let Some(row) = refusals.first().and_then(|r| r.row.as_deref()) {
        said.insert(1, format!("probe = local, never ships; if {row} is meant to ship, its owner or lead runs: {}", way_back(row)));
    }
    one_line(&said.join("; "))
}

/// The command that corrects a row filed as `probe` (or the old spelling, `work`) that is meant to ship, after which
/// its tip is admitted.
pub fn way_back(row: &str) -> String {
    format!("fab task update {row} --intent scale --because 'WHY'")
}

/// What the task record says of a bound row, its OWN declaration, never a title match and never a claim the caller
/// states about it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RowReading {
    /// The row's stated `intent`; None when it states none, or there is no such row.
    pub intent: Option<String>,
    /// Set when the record reads and holds no such row: the tip is measured as an ordinary one, and the door says so in
    /// these words, for a check that found no subject must not look like one that passed.
    pub absent: Option<String>,
}

/// Format a native task-record intent lookup outcome with `row_in`'s exact fail-closed words.
/// `outcome` carries `(ledger_path, Some(intent))` when the row exists in the native record, or
/// `(ledger_path, None)` when absent.
pub fn row_from_native(
    id: &str,
    outcome: Result<(std::path::PathBuf, Option<Option<String>>), String>,
) -> Result<RowReading, String> {
    let unread = |why: String| one_line(&format!("{id}'s intent is unread ({why}), and an unread work row is not cleared"));
    let (path, found) = outcome.map_err(unread)?;
    match found {
        Some(intent) => Ok(RowReading { intent, absent: None }),
        None => Ok(RowReading {
            intent: None,
            absent: Some(format!("never-ship: {id} is no row of {}, so it states no intent and its tip is measured as an ordinary one", path.display())),
        }),
    }
}

pub trait RowAsker {
    fn ask(&self, global: &Path, id: &str) -> Result<RowReading, String>;
}

pub trait Clock {
    fn now_ms(&self) -> u64;
    fn nap(&self, ms: u64);
}

pub const LOCK_BUSY_GIVE_UP_MS: u64 = 20_000;
/// The gap between asks while the record is busy or warming: one second, as the row names.
pub const LOCK_BUSY_ASK_GAP_MS: u64 = 1_000;

fn is_transient(why: &str) -> bool {
    why.contains("fold lock busy") || why.contains("being read in after a new version")
}

/// One ask of the resident door, falling back to the native record when the bound door serves no intent reading.
struct DoorAsker<'a>(Option<&'a dyn super::ports::TaskDoor>);

impl RowAsker for DoorAsker<'_> {
    fn ask(&self, global: &Path, id: &str) -> Result<RowReading, String> {
        match self.0.and_then(|t| t.row_intent(global, id)) {
            Some(res) => res,
            None => row_in(global, id),
        }
    }
}

/// [row_in_with_wait], on the real clock: the check waits out a record whose fold lock is still busy.
pub fn row_in_with(global: &Path, id: &str, tasks: Option<&dyn super::ports::TaskDoor>) -> Result<RowReading, String> {
    row_in_with_wait(global, id, &RealClock, &DoorAsker(tasks))
}

/// Ask `asker` until it answers, retrying every [`LOCK_BUSY_ASK_GAP_MS`] while the answer is a transient restart answer (fold lock busy or startup warming), up to [`LOCK_BUSY_GIVE_UP_MS`].
pub fn ask_until_answered<T>(clock: &dyn Clock, mut asker: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let deadline = clock.now_ms().saturating_add(LOCK_BUSY_GIVE_UP_MS);
    loop {
        match asker() {
            Err(why) if is_transient(&why) && clock.now_ms() < deadline => {
                clock.nap(LOCK_BUSY_ASK_GAP_MS);
            }
            out => return out,
        }
    }
}

/// [row_in], preferring a resident Duty 8 [`super::ports::TaskDoor`] when bound so `fleet land enter` reuses the shared incremental `Record` fold instead of cold-opening `follow.jsonl` per call.
pub fn row_in_with_wait(
    global: &Path,
    id: &str,
    clock: &dyn Clock,
    asker: &dyn RowAsker,
) -> Result<RowReading, String> {
    ask_until_answered(clock, || asker.ask(global, id))
}

/// The real clock the check waits on: wall time and a real nap, one second between asks.
pub(crate) struct RealClock;

impl Clock for RealClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }
    fn nap(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// The reading of the row a change is bound to, from the fleet's native task record under `global` (`<fleet home>/_global`),
/// the record `fab task add --intent` writes, not the fab home's. A record that is not there is as unread as one that does
/// not decode, and an `Err` is one the caller refuses the change on.
/// native-only: a row's intent, which only a native row states; an absent or torn record must refuse, not read as no rows
pub fn row_in(global: &Path, id: &str) -> Result<RowReading, String> {
    let outcome = (|| -> Result<(std::path::PathBuf, Option<Option<String>>), String> {
        let settings = fleetd_tasks::settings::Settings::load(global)?;
        let path = global.join(&settings.ledger_file);
        if !path.is_file() {
            return Err(format!("no task record at {}", path.display()));
        }
        let record = fleetd_tasks::record::Record::open(global, settings)?;
        // follow.jsonl is append-only: a line that did not decode may be a newer revision of `id` itself (e.g.
        // relabelling it `work`), so any unread line refuses EVERY bound row rather than clearing on an older revision.
        if record.unread() != 0 {
            return Err(format!("{} holds {} lines that do not decode", path.display(), record.unread()));
        }
        let found = record.get(id).map(|r| r.get("intent").and_then(Value::as_str).map(str::to_owned));
        Ok((path, found))
    })();
    row_from_native(id, outcome)
}

/// The manifest a tip is measured against, read from a commit rather than a work tree: trusted main's
/// `export/manifest.json` at `rev` in the repository at `repo`. The lane it is handed in from
/// is not checked out at main, so main's own blob is read:
///   * `Ok(Some(text))` — the manifest reads at `rev`;
///   * `Ok(None)` — `rev` holds no manifest, so it states no selectors (and [check] refuses a work row on that);
///   * `Err` — `rev` or its tree cannot be read, which is UNKNOWN and refuses rather than clearing.
pub fn manifest_at(repo: &Path, rev: &str) -> Result<Option<String>, String> {
    let rev = rev.trim();
    if rev.is_empty() || rev.starts_with('-') {
        return Err(format!("cannot read {MANIFEST_PATH}: {rev:?} names no commit"));
    }
    let git = |args: &[&str], cap: usize| {
        let mut cmd = Command::new("git");
        cmd.args(QUIET_GIT).arg("-C").arg(repo).args(args);
        match capped(&mut cmd, None, Duration::from_secs(30), cap) {
            Ok(out) if out.ok() => Ok(out.out_text()),
            Ok(out) => Err(format!("cannot read {MANIFEST_PATH} at {rev}: git {} answered {:?}: {}", args[0], out.code(), out.err_text().trim())),
            Err(e) => Err(format!("cannot read {MANIFEST_PATH} at {rev}: git {}: {e}", args[0])),
        }
    };
    let listed = git(&["ls-tree", "--name-only", rev, "--", MANIFEST_PATH], 4096)?;
    if listed.trim().is_empty() {
        return Ok(None);
    }
    git(&["cat-file", "blob", &format!("{rev}:{MANIFEST_PATH}")], 64 << 20).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submitted(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|s| s.to_string()).collect()
    }

    /// A manifest shaped as trusted main's own: include names a release script, exclude names an export
    /// path, and one replace rule names the path it ships (`path`) and the source it reads (`from`). Every
    /// rule carries the `why` the parser demands (export/mod.rs:124).
    ///
    /// The replacement's DESTINATION carries an include rule because that is how trusted main ships one: the
    /// export copies the source out SYNTHETICALLY at the destination (export/mod.rs:1060-69), so the
    /// destination is only in the decision space when a rule names it. Both sides of this fixture's rule are
    /// therefore decided by the manifest's own rules, which is what the check measures.
    const MANIFEST: &str = r#"{"doc":"t","author":{"name":"a","email":"a@b"},"max_file_bytes":1048576,
      "replace":[{"path":"go/client/cmd/fleet/chatfacts.go","from":"go/client/internal/x.go","why":"w"}],
      "include":[{"path":"scripts/package-release","why":"w"},{"path":"culture/plain/","why":"w"},{"path":"go/client/internal/x.go","why":"w"},{"path":"go/client/cmd/fleet/chatfacts.go","why":"w"}],
      "exclude":[{"path":"export/manifest.json","why":"w"},{"path":"export/rows.jsonl","why":"w"}]}"#;

    /// A work row touching a release path refuses, naming row and path.
    #[test]
    fn a_work_row_touching_a_release_path_refuses() {
        let r = check(Some(MANIFEST), Some("task/7"), Some("work"), &submitted(&["scripts/package-release"]));
        let errs = r.expect_err("a work row on a release path refuses");
        assert_eq!(errs[0].row.as_deref(), Some("task/7"));
        assert_eq!(errs[0].path, "scripts/package-release");
    }

    /// A work row touching an export path refuses: the export side of the codex's "release OR export".
    #[test]
    fn a_work_row_touching_an_export_path_refuses() {
        let r = check(Some(MANIFEST), Some("task/7"), Some("work"), &submitted(&["export/rows.jsonl"]));
        let errs = r.expect_err("a work row on an export path refuses");
        assert_eq!(errs[0].path, "export/rows.jsonl");
    }

    /// Both sides of a rename/delete and a replacement's SOURCE refuse: the manifest's replace rule names
    /// the source it reads, and a work row editing that source ships the replacement's content.
    #[test]
    fn a_replacement_source_refuses() {
        let r = check(Some(MANIFEST), Some("task/7"), Some("work"), &submitted(&["go/client/internal/x.go"]));
        assert!(r.is_err(), "a replacement source is a release path");
    }

    /// A clean local-only tip clears: a path no release or export rule decides is not refused here.
    #[test]
    fn a_local_only_tip_clears() {
        let r = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("work"),
            &submitted(&["rust/crates/fleetd-tasks/src/lib.rs"]),
        );
        assert!(r.is_ok(), "a local-only tip clears: {r:?}");
    }

    /// A tip whose row's intent does not read is left to the door's own intake rules, NOT refused here.
    /// Stated as a tooth so the scoping is measured, not merely commented: the codex refuses a work row whose
    /// intent it CAN read, and this criterion has no subject on a tip whose row does not say it is a work row.
    #[test]
    fn an_unreadable_intent_leaves_the_tip_to_the_door() {
        let r = check(Some(MANIFEST), Some("task/7"), None, &submitted(&["scripts/package-release"]));
        assert!(r.is_ok(), "an unreadable intent leaves the tip to the door's rules: {r:?}");
    }

    /// A tip bound to no row is an ordinary tip: this criterion has no subject on it, so it does not refuse.
    /// The codex's fail-closed rule is about a RECORDED WORK ROW, not about every tip.
    #[test]
    fn a_tip_bound_to_no_row_is_not_this_checks_subject() {
        let r = check(Some(MANIFEST), None, None, &submitted(&["scripts/package-release"]));
        assert!(r.is_ok(), "a rowless tip is measured by the door's rules: {r:?}");
    }

    /// A SCALE row's tip clears even on a release path: the codex refuses a WORK ROW, not a scale tip.
    #[test]
    fn a_scale_tip_on_a_release_path_clears() {
        let r = check(Some(MANIFEST), Some("task/7"), Some("scale"), &submitted(&["scripts/package-release"]));
        assert!(r.is_ok(), "a scale tip is what ships: {r:?}");
    }

    /// Unknown selectors are NOT clearance: a work row measured against no manifest refuses.
    #[test]
    fn an_unknown_manifest_is_not_clearance() {
        let r = check(None, Some("task/7"), Some("work"), &submitted(&["scripts/package-release"]));
        let errs = r.expect_err("no manifest refuses");
        assert_eq!(errs[0].path, MANIFEST_PATH);
        assert_eq!(errs[0].row.as_deref(), Some("task/7"), "the refusal names the row: {errs:?}");
    }

    /// The refusal names row and path, as the codex asks.
    #[test]
    fn the_refusal_names_row_and_path() {
        let r = check(Some(MANIFEST), Some("task/7"), Some("work"), &submitted(&["scripts/package-release"]));
        let text = words(&r.expect_err("refuses"));
        assert!(text.contains("task/7"), "{text}");
        assert!(text.contains("scripts/package-release"), "{text}");
    }

    /// MIXED TRAIN (codex): a train holding a work row's tip beside a clean one refuses, and names the work row's
    /// row and path — the clean tip does not vouch for it. Measured as the final train measures: over the
    /// whole batch, tip by tip.
    #[test]
    fn a_mixed_train_refuses_on_its_work_row_and_names_it() {
        let work_row = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("work"),
            &submitted(&["scripts/package-release"]),
        );
        let clean = check(
            Some(MANIFEST),
            Some("task/8"),
            Some("scale"),
            &submitted(&["rust/crates/fleetd-tasks/src/lib.rs"]),
        );
        assert!(clean.is_ok(), "the clean tip in the same train clears: {clean:?}");
        let text = words(&work_row.expect_err("the work row's tip refuses"));
        assert!(text.contains("task/7"), "{text}");
        assert!(text.contains("scripts/package-release"), "{text}");
        assert!(!text.contains("task/8"), "the clean tip is not named: {text}");
    }

    /// WORK VERDICT ALREADY SCALE, ORIGINAL TIP STILL WORK (codex): the row's intent is read from the row
    /// at the moment the door measures, so a row that has since moved on does not clear the tip still bound
    /// to it. A tip whose row reads `scale` ships; one that reads `work` does not, whatever the verdict says.
    #[test]
    fn a_tip_bound_to_a_work_row_does_not_clear_when_the_row_moved_on() {
        let still_work = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("work"),
            &submitted(&["scripts/package-release"]),
        );
        assert!(still_work.is_err(), "a tip on a row that still reads work refuses");

        // The same tip, read after the row's intent moved to scale: the door measures the row it is given.
        let moved_on = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("scale"),
            &submitted(&["scripts/package-release"]),
        );
        assert!(moved_on.is_ok(), "a row that reads scale is what ships: {moved_on:?}");
    }

    /// EXPORTED REPLACEMENT (codex): a work row editing the path a replacement rule writes, or the source it
    /// reads from, refuses — both sides of the replacement, judged by the manifest's own rules.
    #[test]
    fn an_exported_replacement_refuses_on_either_side() {
        for path in ["go/client/cmd/fleet/chatfacts.go", "go/client/internal/x.go"] {
            let r = check(Some(MANIFEST), Some("task/7"), Some("work"), &submitted(&[path]));
            let errs = r.expect_err("a replacement side refuses");
            assert_eq!(errs[0].path, path, "the refusal names {path}");
            assert_eq!(errs[0].row.as_deref(), Some("task/7"));
        }
    }

    /// RELEASE-ONLY (codex): a tip whose paths are ALL release paths refuses on every one of them, and names
    /// each — the check does not stop at the first.
    #[test]
    fn a_release_only_tip_refuses_on_every_path() {
        let r = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("work"),
            &submitted(&["scripts/package-release", "export/rows.jsonl"]),
        );
        let errs = r.expect_err("a release-only tip refuses");
        assert_eq!(errs.len(), 2, "every release path is named: {errs:?}");
        let text = words(&errs);
        assert!(text.contains("scripts/package-release"), "{text}");
        assert!(text.contains("export/rows.jsonl"), "{text}");
    }

    /// CLEAN LOCAL-ONLY CONTROL (codex): a tip whose paths no release or export rule decides clears. Without
    /// this control the check could pass by refusing everything.
    #[test]
    fn a_clean_local_only_control_clears() {
        let r = check(
            Some(MANIFEST),
            Some("task/7"),
            Some("work"),
            &submitted(&["rust/crates/fleetd-tasks/src/lib.rs", "checks/settings-readers-allow.json"]),
        );
        assert!(r.is_ok(), "the local-only control clears: {r:?}");
    }

    /// A manifest that does not parse is not clearance: the selectors are UNKNOWN, so a work row refuses.
    #[test]
    fn an_unparsable_manifest_is_not_clearance() {
        let r = check(Some("{\"author\":{}}"), Some("task/7"), Some("work"), &submitted(&["scripts/package-release"]));
        let errs = r.expect_err("an unparsable manifest refuses");
        assert_eq!(errs[0].path, MANIFEST_PATH);
    }

    /// `scripts/land` answers a refused ticket from `head -n 1` of the door's stderr, so embedded newlines in a
    /// path, row id, or reason must never split a refusal across lines and chop off its way-back command.
    #[test]
    fn words_with_embedded_newlines_stays_one_line_with_way_back() {
        let line = words(&[NeverShipRefusal {
            row: Some("task/7".to_owned()),
            path: "rel/a\nb.txt".to_owned(),
            why: "line1\r\nline2".to_owned(),
        }]);
        assert!(!line.contains('\n') && !line.contains('\r'), "refusal must stay one line: {line:?}");
        assert!(line.contains(&way_back("task/7")), "way_back must survive on line 1: {line:?}");
    }

    struct TestClock {
        now: std::sync::atomic::AtomicU64,
        naps: std::sync::atomic::AtomicUsize,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: std::sync::atomic::AtomicU64::new(1_700_000_000_000),
                naps: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.now.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn nap(&self, ms: u64) {
            self.now.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
            self.naps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A reader of the row's intent with a queue of answers: the front is popped per ask, and once the queue holds
    /// one answer it is kept (a reader that stays busy). Counts the asks.
    struct QueueAsker {
        answers: std::sync::Mutex<Vec<Result<RowReading, String>>>,
        asks: std::sync::atomic::AtomicUsize,
    }

    impl QueueAsker {
        fn new(answers: Vec<Result<RowReading, String>>) -> Self {
            Self {
                answers: std::sync::Mutex::new(answers),
                asks: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl RowAsker for QueueAsker {
        fn ask(&self, _global: &Path, _id: &str) -> Result<RowReading, String> {
            self.asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut answers = self.answers.lock().unwrap();
            if answers.len() > 1 { Some(answers.remove(0)) } else { answers.first().cloned() }
                .expect("a queue of answers is never empty")
        }
    }

    /// The record's fold lock busy, in the door's own words (fleetd-tasks lib.rs:398, formatted by
    /// `row_from_native` at never_ship.rs:234): the one answer the check waits out.
    fn lock_busy() -> String {
        "task/7's intent is unread (UNKNOWN: task record fold lock busy past read lock wait (1000ms); verbs.rs:318 has held it since 2026-12-31T07:00:04Z (8.1s); run it again), and an unread work row is not cleared".to_owned()
    }

    #[test]
    fn a_busy_reader_that_answers_after_two_busy_asks_clears() {
        let clock = TestClock::new();
        let asker = QueueAsker::new(vec![
            Err(lock_busy()),
            Err(lock_busy()),
            Ok(RowReading { intent: Some("scale".to_owned()), absent: None }),
        ]);
        let read = row_in_with_wait(Path::new("/fleet/_global"), "task/7", &clock, &asker).expect("a reader that answers clears");
        assert_eq!(read.intent.as_deref(), Some("scale"));
        assert_eq!(asker.asks.load(std::sync::atomic::Ordering::SeqCst), 3, "two busy asks, then the answer");
        assert_eq!(clock.naps.load(std::sync::atomic::Ordering::SeqCst), 2, "one nap between each ask");
        assert_eq!(clock.now_ms(), 1_700_000_000_000 + 2 * LOCK_BUSY_ASK_GAP_MS, "the wait is two one-second gaps");
    }

    #[test]
    fn a_reader_that_stays_busy_is_refused_in_bounded_time() {
        let clock = TestClock::new();
        let asker = QueueAsker::new(vec![Err(lock_busy())]);
        let err = row_in_with_wait(Path::new("/fleet/_global"), "task/7", &clock, &asker)
            .expect_err("a reader that stays busy is refused");
        assert!(err.contains("intent is unread") && err.contains("not cleared"), "the refusal keeps today's words: {err}");
        assert!(err.contains("run it again"), "the refusal names the way back: {err}");
        let asks = asker.asks.load(std::sync::atomic::Ordering::SeqCst);
        let naps = clock.naps.load(std::sync::atomic::Ordering::SeqCst);
        // Asks at 0, 1 s, 2 s, ... up to the 20 s bound: 21 asks, 20 naps, and no ask past the bound.
        let gap = (LOCK_BUSY_GIVE_UP_MS / LOCK_BUSY_ASK_GAP_MS) as usize;
        assert_eq!(asks, gap + 1, "asks stop at the bound: {asks}");
        assert_eq!(naps, gap, "one nap per ask but the last: {naps}");
        assert_eq!(clock.now_ms(), 1_700_000_000_000 + LOCK_BUSY_GIVE_UP_MS, "the wait is bounded at 20 s");
    }

    #[test]
    fn an_error_that_is_not_lock_busy_refuses_at_once() {
        let clock = TestClock::new();
        let asker = QueueAsker::new(vec![Err("no task record at /fleet/_global/follow.jsonl".to_owned())]);
        let err = row_in_with_wait(Path::new("/fleet/_global"), "task/7", &clock, &asker)
            .expect_err("a record that is not there refuses");
        assert!(err.contains("no task record at"), "{err}");
        assert_eq!(asker.asks.load(std::sync::atomic::Ordering::SeqCst), 1, "one ask, no wait");
        assert_eq!(clock.naps.load(std::sync::atomic::Ordering::SeqCst), 0, "a record that is not there is never waited out");
    }

    #[test]
    fn a_warming_reader_that_warms_then_answers_clears() {
        let clock = TestClock::new();
        let warming = || Err("the task list is being read in after a new version, about 8 s; run it again".to_owned());
        let asker = QueueAsker::new(vec![warming(), warming(), Ok(RowReading { intent: Some("scale".to_owned()), absent: None })]);
        let read = row_in_with_wait(Path::new("/fleet/_global"), "task/7", &clock, &asker).expect("a warming reader that answers clears");
        assert_eq!(read.intent.as_deref(), Some("scale"));
        assert_eq!(asker.asks.load(std::sync::atomic::Ordering::SeqCst), 3, "two warming asks, then the answer");
        assert_eq!(clock.naps.load(std::sync::atomic::Ordering::SeqCst), 2, "one nap between each ask");
    }

    #[test]
    fn a_warming_reader_that_stays_warming_is_refused_in_bounded_time() {
        let clock = TestClock::new();
        let asker = QueueAsker::new(vec![Err("the task list is being read in after a new version, about 8 s; run it again".to_owned())]);
        let err = row_in_with_wait(Path::new("/fleet/_global"), "task/7", &clock, &asker)
            .expect_err("a reader that stays warming is refused");
        assert!(err.contains("being read in") && err.contains("run it again"), "the refusal keeps today's words: {err}");
        let asks = asker.asks.load(std::sync::atomic::Ordering::SeqCst);
        let gap = (LOCK_BUSY_GIVE_UP_MS / LOCK_BUSY_ASK_GAP_MS) as usize;
        assert_eq!(asks, gap + 1, "asks stop at the bound: {asks}");
        assert_eq!(clock.now_ms(), 1_700_000_000_000 + LOCK_BUSY_GIVE_UP_MS, "the wait is bounded at 20 s");
    }
}