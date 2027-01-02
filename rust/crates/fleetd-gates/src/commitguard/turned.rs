//! A commit, push or landing check's refusal as the owner's `judge.guard_modes` has it (fleetd_infra::guardmodes): the one
//! place this door asks. The setting is read when a check has refused, never at the hook's install, so his word holds from
//! the next commit on; a check that passes reads nothing.
//!
//! The settings are those of the estate this program was released into, which its own path names: the hook runs the
//! release's fleetd by its whole path, so no `FLEET_HOME` on a commit's command line can bring a settings file of its own.
//! A program outside a release (a build under test) has only the fleet home it was given.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fleetd_infra::guardmodes::{self, BYPASS_PREFIX};
use fleetd_infra::release_estate::{RELEASES_DIR, STAGING_RELEASES_DIR};
use fleetd_store::settings::products::{fleet_at, guard_modes};

use super::git::Repo;

/// `turned-down`'s answer that every refusal it was asked of is a note or off. Not 0 and none of a check's own answers:
/// any other exit, a program that did not run among them, leaves the refusal standing.
pub const TURNED_DOWN: i32 = 9;

/// `GLOBAL` of a program at `GLOBAL/artifacts/.../releases/NAME/bin/PROGRAM` (or `releases-staging`), else `given`. Shared
/// with the attribution rung, which reads its marks and its mode from the same estate (trailer.rs).
pub(super) fn estate(program: &Path, given: &Path) -> PathBuf {
    let releases = program.ancestors().nth(3).filter(|at| at.ends_with(RELEASES_DIR) || at.ends_with(STAGING_RELEASES_DIR));
    let artifacts = releases.and_then(|at| at.ancestors().find(|at| at.ends_with("artifacts")));
    artifacts.and_then(Path::parent).unwrap_or(given).to_path_buf()
}

pub(super) fn down(given: &Path, id: &str) -> bool {
    guard_modes(&fleet_at(&estate(&std::env::current_exe().unwrap_or_default(), given))).stands(id, String::new(), &mut Vec::new()).is_none()
}

/// What is left of the refusals `(id, reason)` when the owner turned every one of them down: their notes, each counted.
/// Count each turned-down part even if a different refusal still stands.
pub(super) fn all_down(repo: &Repo, given: &Path, refusals: &[(String, String)]) -> Option<String> {
    let global = estate(&std::env::current_exe().unwrap_or_default(), given);
    let modes = guard_modes(&fleet_at(&global));
    let mut turned = Vec::new();
    let mut blocked = false;
    for (id, reason) in refusals {
        blocked |= modes.stands(id, reason.clone(), &mut turned).is_some();
    }
    let seat = super::rail_push::seat(repo);
    turned.iter().for_each(|t| t.count(&global, BYPASS_PREFIX, seat.as_deref()));
    if blocked { return None; }
    Some(turned.into_iter().filter_map(|t| t.said).map(|said| said + "\n").collect())
}

/// Run one check. Its refusal (any exit but 0) under the id `id` goes out as it is, or as what [`all_down`] leaves of it.
pub fn check(repo: &Repo, global: &Path, id: &str, out: &mut dyn Write, err: &mut dyn Write, run: impl FnOnce(&mut dyn Write, &mut dyn Write) -> i32) -> i32 {
    let (mut said, mut told) = (Vec::new(), Vec::new());
    let rc = run(&mut said, &mut told);
    if rc != 0 {
        let text = String::from_utf8_lossy(if told.is_empty() { &said } else { &told }).into_owned();
        let reason = text.find("REFUSED:").map_or(text.as_str(), |at| &text[at..]).to_owned();
        if let Some(notes) = all_down(repo, global, &[(id.to_owned(), reason)]) {
            let _ = err.write_all(notes.as_bytes());
            return 0;
        }
    }
    let _ = out.write_all(&said);
    let _ = err.write_all(&told);
    rc
}

/// `turned-down RUNG`, asked by the hook when the checks program refused, its whole answer on stdin: every check it names
/// (`failed checks: a b`, else its `remedy NAME:` lines) must be turned down, as `RUNG/NAME`; one that names none is `RUNG`.
pub fn main(args: &[String], repo: &Repo, global: &Path, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    let [rung] = args else {
        let _ = writeln!(err, "usage: fleetd commit-guard turned-down RUNG < THE REFUSAL");
        return 2;
    };
    let mut text = String::new();
    if stdin.read_to_string(&mut text).is_err() {
        return 1;
    }
    let remedies: Vec<(&str, &str)> = text.lines().filter_map(|l| l.strip_prefix("remedy ")?.split_once(": ")).collect();
    let mut names: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("failed checks: ")).flat_map(str::split_whitespace).collect();
    names.extend(remedies.iter().map(|(name, _)| *name));
    names.sort_unstable();
    names.dedup();
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("it gave no reason");
    let refusals: Vec<(String, String)> = if names.is_empty() {
        vec![(rung.clone(), first.to_owned())]
    } else {
        let why = |name: &str| remedies.iter().find(|(n, _)| *n == name).map_or(first, |(_, why)| why).to_owned();
        names.iter().map(|name| (guardmodes::id(rung, Some(name)), why(name))).collect()
    };
    match all_down(repo, global, &refusals) {
        Some(notes) => {
            let _ = err.write_all(notes.as_bytes());
            TURNED_DOWN
        }
        None => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    // danger: refusal: a commit check he turned down that still holds the commit is one nobody can change, and one word on
    // one check must not let through what another check found
    #[test]
    fn his_word_on_a_commit_check_holds_at_the_next_commit_and_only_for_the_check_it_names() {
        let root = std::env::temp_dir().join(format!("g5-turned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        let repo = Repo::at(root.join("work"));
        assert!(repo.git(&["init", "-q", "."]).ok());
        std::fs::write(root.join("work/a.txt"), "<<<<<<< ours\none\n=======\ntwo\n>>>>>>> theirs\n").unwrap();
        assert!(repo.git(&["add", "a.txt"]).ok());
        let ask = |modes: Value, args: &[&str], stdin: &str| {
            std::fs::write(root.join("settings.json"), json!({guardmodes::KEY: modes}).to_string()).unwrap();
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = super::super::run_in(&repo, &args, &root, &root, &mut stdin.as_bytes(), &mut out, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        let staged = |modes: Value| ask(modes, &["conflict-marker", "--staged"], "");
        let refused = staged(json!({}));
        assert!(refused.0 == 1 && refused.1.contains("REFUSED"), "{refused:?}");
        let (rc, said) = staged(json!({"conflict-marker": "note"}));
        assert!(rc == 0 && said.starts_with("[fleet conflict-marker] only a note, by the owner's choice: "), "{rc} {said}");
        assert_eq!(staged(json!({"conflict-marker": "off"})), (0, String::new()));
        for back in [json!({"conflict-marker": 1}), json!({"secret": "off"}), json!({})] {
            assert_eq!(staged(back.clone()), refused, "{back}");
        }

        let scan = "a.rs:1: LEAK: a path\nremedy leak: take the path out\nremedy reach: call it\nfailed checks: leak reach\n";
        let turned = |modes: Value| ask(modes, &["turned-down", "edit-checks"], scan);
        assert_eq!(turned(json!({"edit-checks/reach": "off"})), (1, String::new()), "the leak still holds the commit");
        let note = "[fleet edit-checks/leak] only a note, by the owner's choice: take the path out\n".to_owned();
        assert_eq!(turned(json!({"edit-checks/reach": "off", "edit-checks/leak": "note"})), (TURNED_DOWN, note));

        let rows = std::fs::read_to_string(root.join(".state/friction.jsonl")).unwrap();
        let rows: Vec<(String, String)> = rows.lines().map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|r| (r["guard"].as_str().unwrap().to_owned(), r["reason"].as_str().unwrap().to_owned())).collect();
        let row = |guard: &str, reason: &str| (guard.to_owned(), reason.to_owned());
        assert_eq!(rows, [row("conflict-marker", "bypass:note.conflict-marker"), row("conflict-marker", "bypass:off.conflict-marker"),
            row("edit-checks", "bypass:off.reach"), row("edit-checks", "bypass:note.leak"), row("edit-checks", "bypass:off.reach")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a fleet home named on the commit's own command line would bring settings that switch every check off
    #[test]
    fn a_released_program_reads_its_own_estate_and_no_other() {
        let given = Path::new("/given/_global");
        let released = Path::new("/srv/f/_global/artifacts/fleet/releases/abc/bin/fleetd");
        assert_eq!(estate(released, given), Path::new("/srv/f/_global"));
        let staged = Path::new("/srv/f/_global/artifacts/fleet/releases-staging/abc/bin/fleetd");
        assert_eq!(estate(staged, given), Path::new("/srv/f/_global"));
        assert_eq!(estate(Path::new("/build/target/debug/fleetd"), given), given);
    }
}
