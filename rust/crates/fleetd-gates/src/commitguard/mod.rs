//! ```text
//!     fleetd commit-guard identity --allow IDENTITIES          who git will record (identity.rs)
//!     fleetd commit-guard verify-carry                         the extraction-carry declaration (conflict.rs)
//!     fleetd commit-guard conflict-marker --staged             merge-conflict marker lines this commit adds
//!     fleetd commit-guard secret --staged --patterns JSON [--admit-file PATH]
//!     fleetd commit-guard never-track --staged                 never-track paths, private needles, bulk data (nevertrack.rs)
//!     fleetd commit-guard runner-manifest --staged [--root PATH]   staged runner closure and pins
//!     fleetd commit-guard seam-declare --staged [--root PATH]      staged module declarations
//!     fleetd commit-guard change-note --staged [--root PATH]       staged release notes
//!     fleetd commit-guard help-companion --staged [--root PATH]    staged help and companion files
//!     fleetd commit-guard lane-discipline --staged             the commit's venue: no origination on the shared trunk (rail_venue.rs)
//!     fleetd commit-guard in-flight-gate                       no commit while this room's gate runs (rail_venue.rs)
//!     fleetd commit-guard private-name --staged [--audience A] [--admit-file PATH] [--admit-id-len N]   (rail_private_name.rs)
//!     fleetd commit-guard private-name --change [--pass WORD]          the same lists over the lines this commit adds
//!     fleetd commit-guard private-name-range BASE TIP [--pass WORD]    the same over a lane's range, before the queue
//!     fleetd commit-guard retired-word --staged [--ledger PATH] [--binding-enabled 0|1]   ratchet participation (rail_scope.rs)
//!     fleetd commit-guard hardcode --staged                    hardcode-rung participation (rail_scope.rs)
//!     fleetd commit-guard hostpath --pre-push [remote [url]]   host paths in a push to a remote not proven private (hostpath.rs)
//!     fleetd commit-guard upstream-tips REMOTE [URL]           what an approved upstream has published (upstream.rs)
//!     fleetd commit-guard shared-history [--catch-up-timeout=S] [remote [url]]   a push's history against the destination (history.rs)
//!     fleetd commit-guard push-land [remote [url]]     a trunk push that drops trunk work or carries held history (rail_push.rs)
//!     fleetd commit-guard lease-fence [remote [url]]   a lane push by a seat whose lease moved; lane-base and authorship ride it
//!     fleetd commit-guard push-tests [remote [url]]    a trunk push whose selected tests show a NEW red (land::pushtests)
//!     fleetd commit-guard authorship --base BASE TIP...   a land member whose commits not on BASE credit a model (rail_push.rs)
//!     fleetd commit-guard trailer PATH                         no AI authoring line in the message (trailer.rs)
//!     fleetd commit-guard commit-message PATH                  Fleet-* provenance trailers, by policy (provenance.rs)
//!     fleetd commit-guard commit-note [--ref R] [--carry C]    the commit -> session note (commit_note.rs; post-commit)
//!     fleetd commit-guard record-provenance                    an opted-out commit's identity beside its sha (post-commit)
//!     fleetd commit-guard install [--repo DIR]... [--registered] [--repos-from FILE] [--apply] [--profile leak|rail]
//!     fleetd commit-guard regressions [--repo DIR]... [--repos-from FILE] [--registered]   the guard census
//!     fleetd commit-guard remove-clone PATH [--dry-run] [--apply [--losing CODE]]   remove a clean standalone clone with its frozen hooks
//! ```
//!
//! Rail conversion requires review of both existing hook bodies. The repo operator records their exact lowercase SHA-256
//! digests under `pre-commit` and `pre-merge-commit` in `rail-reviewed-predecessors.json` beside the hooks, outside the worktree.
//! The installer does not create this evidence, rejects a group/world-writable record and leaves both hooks unchanged if
//! either existing predecessor is neither byte-identical to the native replacement nor covered by the review.

pub mod commit_note;
pub mod conflict;
pub mod git;
pub mod hooks;
pub mod hostpath;
pub mod identity;
pub mod install;
pub mod history;
pub mod hook_trial;
pub mod nevertrack;
pub mod provenance;
mod rail_change_note;
mod rail_help_companion;
pub mod rail_private_name;
pub mod rail_push;
mod rail_runner_manifest;
pub mod rail_scope;
mod rail_seam_declare;
mod rail_staged;
mod rail_transaction;
pub mod rail_venue;
pub mod regressions;
pub mod remove_clone;
pub mod secret;
pub mod trailer;
pub mod upstream;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: fleetd commit-guard identity|verify-carry|conflict-marker|secret|never-track|runner-manifest|seam-declare|change-note|help-companion|lane-discipline|in-flight-gate|private-name|private-name-range|retired-word|hardcode|hostpath|upstream-tips|shared-history|push-land|lease-fence|push-tests|authorship|trailer|commit-message|commit-note|record-provenance|install ARGS...|regressions ARGS...|remove-clone PATH [--dry-run] [--apply [--losing CODE]]";

struct Roots<'a> {
    estate: &'a Path,
    global: &'a Path,
}

/// `fleetd commit-guard ARGS`: rungs judge the repository at the working directory. Only the lease fence asks the
/// front for the root the native custody writer uses; the installer and other settings readers keep their roots.
pub fn cli(args: &[String], estate: &Path, global: &Path, custody_root: impl FnOnce() -> Result<PathBuf, String>) -> i32 {
    let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
    dispatch(&git::Repo::at("."), args, Roots { estate, global }, custody_root,
        &mut std::io::stdin().lock(), &mut stdout.lock(), &mut stderr.lock())
}

pub fn run(args: &[String], estate: &Path, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_in(&git::Repo::at("."), args, estate, global, &mut std::io::stdin().lock(), out, err)
}

/// `run` judging `repo` (its root and its environment overlay) instead of the working directory and the process's.
pub fn run_in(repo: &git::Repo, args: &[String], estate: &Path, global: &Path, stdin: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    dispatch(repo, args, Roots { estate, global }, || Ok(global.to_path_buf()), stdin, out, err)
}

/// A guarded repository is put on the installer's record by its own hooks, at a commit and at a push: a clone armed before
/// there was a record is in no list, and unrecorded its hooks move with no release. It judges nothing, so it says nothing.
fn record_guarded(repo: &git::Repo, estate: &Path) {
    let common = repo.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]).text();
    let Some(top) = common.trim_end().strip_suffix("/.git").map(Path::new) else { return };
    if fleetd_infra::guardhooks::armed(top).is_ok_and(|guards| !guards.is_empty()) {
        let _ = fleetd_infra::guardhooks::record(estate, top);
    }
}

fn dispatch(repo: &git::Repo, args: &[String], Roots { estate, global }: Roots<'_>, custody_root: impl FnOnce() -> Result<PathBuf, String>, stdin: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let repo = repo.clone();
    let rest = args.get(1..).unwrap_or(&[]);
    if matches!(args.first().map(String::as_str), Some("identity" | "shared-history")) {
        record_guarded(&repo, estate);
    }
    match args.first().map(String::as_str) {
        Some("identity") => identity::main(rest, &repo, err),
        Some("verify-carry") if rest.is_empty() => conflict::verify_carry(&repo, err),
        Some("conflict-marker") => conflict::main(rest, &repo, err),
        Some("secret") => secret::main(rest, &repo, err),
        Some("never-track") => nevertrack::main(rest, &repo, err),
        Some("runner-manifest") => rail_staged::Rung::Runner.run(rest, repo, out, err),
        Some("seam-declare") => rail_staged::Rung::Seam.run(rest, repo, out, err),
        Some("change-note") => rail_staged::Rung::Note.run(rest, repo, out, err),
        Some("help-companion") => rail_staged::Rung::Help.run(rest, repo, out, err),
        Some("lane-discipline") => rail_venue::lane_discipline(rest, &repo, err),
        Some("in-flight-gate") => rail_venue::in_flight_gate(rest, &repo, err),
        Some("private-name") => rail_private_name::main(rest, &repo, err),
        Some("private-name-range") if !rest.is_empty() => {
            let argv: Vec<String> = std::iter::once("--range".to_owned()).chain(rest.iter().cloned()).collect();
            rail_private_name::main(&argv, &repo, err)
        }
        Some("retired-word") => rail_scope::retired_word(rest, &repo, err),
        Some("hardcode") => rail_scope::hardcode(rest, &repo, err),
        Some("hostpath") => hostpath::main(rest, &repo, global, stdin, err),
        Some("upstream-tips") => upstream::main(rest, &repo, global, err),
        Some("shared-history") => history::main(rest, &repo, stdin, err, &history::push_argv),
        Some("push-land") => rail_push::push_land(rest, &repo, global, stdin, err),
        Some("lease-fence") => rail_push::lease_fence(rest, &repo, global, custody_root, stdin, err),
        Some("push-tests") => rail_push::push_tests(rest, &repo, global, stdin, err),
        Some("authorship") => rail_push::land_authorship(rest, &repo, global, out, err),
        Some("trailer") => trailer::main(rest, &repo, global, err),
        Some("commit-note") => commit_note::main(rest, &repo, out, err),
        Some(w @ ("commit-message" | "record-provenance")) => provenance::main(w, rest, &repo, global, err),
        Some("install") => install::main(rest, estate, global, out, err),
        Some("regressions") => regressions::main(rest, estate, global, out, err),
        Some("remove-clone") => remove_clone::main(rest, estate, global, out, err),
        Some("-h" | "--help") => {
            let _ = writeln!(out, "{USAGE}");
            0
        }
        _ => {
            let _ = writeln!(err, "{USAGE}");
            2
        }
    }
}
