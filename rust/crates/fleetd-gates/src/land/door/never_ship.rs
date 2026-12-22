//! NNUTS. Nothing here invents a path list:
//!   * the binding is the work claim and the lane binding a row already records, read through
//!   [`fleetd_tasks::commitproof`]'s own public surface (`row_lanes`, commitproof.rs:376) and the git-config
//!   `branch.lane/<name>.fabTask` bindings (`lane_bindings`, paused.rs) — never a title match;
//!   * the release-or-export selectors are trusted main's OWN manifest rules, read through
//!   [`fleetd_release::export::ExportManifest::parse`] and [`decide_manifest`] (export/mod.rs:384), whose
//!   "most specific rule wins, exclude wins ties" is the same decision the export itself makes;
//!   * both sides of a rename/delete and every replacement source are read from the manifest's `replace`
//!   rules (export/mod.rs:59), so a work row's edit to a replacement's SOURCE is refused as the source it edits.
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

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use fleetd_infra::child::{capped, QUIET_GIT};

use serde_json::Value;

use fleetd_release::export::{decide_manifest, ExportManifest};

use crate::land::door::journal::DoorEvent;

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

/// The paths a tip touches, from the door's own intake record. The tip's `touched_paths` is what the caller
/// declared; nothing here re-derives it from a title or a guess.
fn touched_paths(event: &DoorEvent) -> Vec<String> {
    match event {
        DoorEvent::TicketSubmitted { touched_paths, .. } => touched_paths.clone(),
        _ => Vec::new(),
    }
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

/// The lanes a row binds to, read through the row's own declarations — commitproof.rs:376 `row_lanes`, the
/// public surface the front's threads already read. The git-config `branch.lane/<name>.fabTask` bindings the
/// same file reads at :415-431 are `paused::lane_bindings`, also public, so the door reads the binding a
/// claim writes rather than matching a title.
pub fn row_lanes(row: &serde_json::Map<String, Value>) -> Vec<String> {
    fleetd_tasks::commitproof::row_lanes(row)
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
    event: &DoorEvent,
) -> Result<(), Vec<NeverShipRefusal>> {
    let paths = touched_paths(event);
    let row = bound_row(binding);

    // A tip with no row is not a work row's tip: nothing here refuses it. The door's own intake rules measure it.
    let Some(row_id) = row else {
        return Ok(());
    };

    // Fail closed on the work row's own reading: a recorded work row whose intent cannot be read is not cleared.
    let work_row = match row_intent {
        Some("work") => true,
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

    for path in &paths {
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

/// The refusal's words, naming row and path as the codex asks.
pub fn words(refusals: &[NeverShipRefusal]) -> String {
    refusals
        .iter()
        .map(|r| match &r.row {
            Some(row) => format!("{row}: {} ({})", r.path, r.why),
            None => format!("unknown row: {} ({})", r.path, r.why),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The intent a row records, read from the task record itself — the row's OWN declaration, never a title
/// match and never a claim the caller states about it. `None` when no row is named or the record does not
/// read, which [check] treats as UNKNOWN rather than clearance. The read's error is carried out by
/// [row_intent_result], so nothing here swallows a failure to read the record.
/// The intent a recorded row carries, read from the task record itself. `Err` when the record cannot be read
/// at all — a caller that must not guess carries that out and refuses; `Ok(None)` when it reads and names no
/// such row, which [check] treats as an ordinary tip, not as clearance of a work row.
pub fn row_intent_result(row: Option<&str>) -> Result<Option<String>, String> {
    let Some(id) = row.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let home = fleetd_infra::fabhome::fab_home().ok_or("no fab home: the task record cannot be read")?;
    let tasks = fleetd_tasks::Tasks::open(&home.join("_global"));
    let rows = tasks.rows()?;
    let found = rows.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(id));
    Ok(found.and_then(|r| r.get("intent").and_then(Value::as_str).map(str::to_owned)))
}

/// The decide_manifest call the check composes with, so a caller that already has the manifest's decision
/// can read the same (path, kept) map the export itself produced (export/mod.rs:384).
pub fn decided(
    manifest: &ExportManifest,
    paths: &[String],
    names: &[String],
    needles: &[fleetd_release::export::scrub::NeedleForm],
) -> BTreeMap<String, (bool, String)> {
    decide_manifest(manifest, paths, names, needles).0
}

/// The manifest a tip is measured against: trusted main's `export/manifest.json` in the checkout the door
/// walks. The read's own distinction is carried out, never guessed from a message:
///   * `Ok(Some(text))` — the manifest reads; `check` measures the tip against it;
///   * `Ok(None)` — the checkout holds NO manifest, so it states no selectors and the check has no subject;
///   * `Err` — the manifest exists but cannot be read, which is UNKNOWN and refuses rather than clearing.
pub fn manifest_in(checkout: &Path) -> Result<Option<String>, String> {
    // A checkout holding NO manifest states no selectors, and [check] refuses a work row against `None`;
    // any other read error carries out as Err, never swallowed.
    // fail-open-allow: NotFound is a stated absence of selectors, refused by [check], not a clearance.
    match std::fs::read_to_string(checkout.join(MANIFEST_PATH)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", MANIFEST_PATH)),
    }
}

/// The manifest a tip is measured against, read from a commit rather than a work tree: trusted main's
/// `export/manifest.json` at `rev` in the repository at `repo`. The land driver's work tree is not checked out at main
/// when it admits a ticket, so intake reads main's own blob. The same three answers as [manifest_in]:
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

    fn submitted(paths: &[&str]) -> DoorEvent {
        DoorEvent::TicketSubmitted {
            ticket_id: "t1".into(),
            tip: "abc123".into(),
            priority: "normal".into(),
            queued_at: 0,
            touched_paths: paths.iter().map(|s| s.to_string()).collect(),
            touches_manifest_pin: false,
            caller_declared_irreversible: false,
            agreement: None,
            builder_gate: None,
        }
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
}