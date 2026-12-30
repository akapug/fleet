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
//!     fleetd commit-guard private-name --change                        the same lists over the lines this commit adds
//!     fleetd commit-guard retired-word --staged [--ledger PATH] [--binding-enabled 0|1]   ratchet participation (rail_scope.rs)
//!     fleetd commit-guard hardcode --staged                    hardcode-rung participation (rail_scope.rs)
//!     fleetd commit-guard hostpath --pre-push [remote [url]]   host paths in a push to a remote not proven private (hostpath.rs)
//!     fleetd commit-guard upstream-tips REMOTE [URL]           what an approved upstream has published (upstream.rs)
//!     fleetd commit-guard shared-history [--catch-up-timeout=S] [remote [url]]   a push's history against the destination (history.rs)
//!     fleetd commit-guard push-land [remote [url]]     a trunk push that drops trunk work or carries held history (rail_push.rs)
//!     fleetd commit-guard lease-fence [remote [url]]   a lane push by a seat whose lease moved; lane-base and authorship ride it
//!     fleetd commit-guard push-tests [remote [url]]    a trunk push whose selected tests show a NEW red (land::pushtests)
//!     fleetd commit-guard authorship --base BASE TIP...   a land member whose commits not on BASE credit a model (rail_push.rs)
//!     fleetd commit-guard turned-down RUNG < REFUSAL   exit 9 when the owner turned down every check it names (turned.rs)
//!     fleetd commit-guard trailer PATH                         no AI authoring line in the message (trailer.rs)
//!     fleetd commit-guard commit-message PATH                  Fleet-* provenance trailers, by policy (provenance.rs)
//!     fleetd commit-guard commit-note [--ref R] [--carry C]    the commit -> session note (commit_note.rs; post-commit)
//!     fleetd commit-guard record-provenance                    an opted-out commit's identity beside its sha (post-commit)
//!     fleetd commit-guard install [--repo DIR]... [--registered] [--repos-from FILE] [--apply] [--profile leak|rail]
//!     fleetd commit-guard regressions [--repo DIR]... [--repos-from FILE] [--registered]   the guard census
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
mod turned;
pub mod upstream;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: fleetd commit-guard identity|verify-carry|conflict-marker|secret|never-track|runner-manifest|seam-declare|change-note|help-companion|lane-discipline|in-flight-gate|private-name|retired-word|hardcode|hostpath|upstream-tips|shared-history|push-land|lease-fence|push-tests|authorship|turned-down|trailer|commit-message|commit-note|record-provenance|install ARGS...|regressions ARGS...";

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

/// The working-directory entry the tests drive; the live door is `cli` through dispatch.
#[doc(hidden)]
pub fn run(args: &[String], estate: &Path, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_in(&git::Repo::at("."), args, estate, global, &mut std::io::stdin().lock(), out, err)
}

/// `run` judging `repo` (its root and its environment overlay) instead of the working directory and the process's.
pub fn run_in(repo: &git::Repo, args: &[String], estate: &Path, global: &Path, stdin: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    dispatch(repo, args, Roots { estate, global }, || Ok(global.to_path_buf()), stdin, out, err)
}

/// A session that runs on through a rename still declares its old name: every rung reads the name its seat has now.
fn seat_as_now(repo: &mut git::Repo, global: &Path) {
    let front = provenance::records_dir(repo, global).parent().map(Path::to_path_buf).unwrap_or_default();
    for key in ["FLEET_CHAT_NAME", "FAB_CHAT_NAME", "MELD_CHAT_NAME"] {
        let Some(said) = repo.var(key) else { continue };
        let now = fleetd_chat::current_seat_name(global, &front, said.clone());
        if now != said { repo.env.push((key.to_owned(), now)); }
    }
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
    let mut repo = repo.clone();
    seat_as_now(&mut repo, global);
    let rest = args.get(1..).unwrap_or(&[]);
    if matches!(args.first().map(String::as_str), Some("identity" | "shared-history")) {
        record_guarded(&repo, estate);
    }
    // Each check under the id its refusals are counted by; what goes out is what `judge.guard_modes` leaves of its refusal.
    let mut check = |id: &str, run: &mut dyn FnMut(&mut dyn Write, &mut dyn Write) -> i32| turned::check(&repo, global, id, out, err, run);
    match args.first().map(String::as_str) {
        Some("identity") => check("identity", &mut |_, err| identity::main(rest, &repo, err)),
        Some("verify-carry") if rest.is_empty() => check("extraction-carry", &mut |_, err| conflict::verify_carry(&repo, err)),
        Some("conflict-marker") => check("conflict-marker", &mut |_, err| conflict::main(rest, &repo, err)),
        Some("secret") => check("secret", &mut |_, err| secret::main(rest, &repo, err)),
        Some("never-track") => check("never-track", &mut |_, err| nevertrack::main(rest, &repo, err)),
        Some("runner-manifest") => check("runner-manifest", &mut |out, err| rail_staged::Rung::Runner.run(rest, repo.clone(), out, err)),
        Some("seam-declare") => check("seam-declare", &mut |out, err| rail_staged::Rung::Seam.run(rest, repo.clone(), out, err)),
        Some("change-note") => check("change-note", &mut |out, err| rail_staged::Rung::Note.run(rest, repo.clone(), out, err)),
        Some("help-companion") => check("help-companion", &mut |out, err| rail_staged::Rung::Help.run(rest, repo.clone(), out, err)),
        Some("lane-discipline") => check("lane-discipline", &mut |_, err| rail_venue::lane_discipline(rest, &repo, err)),
        Some("in-flight-gate") => check("in-flight-gate", &mut |_, err| rail_venue::in_flight_gate(rest, &repo, err)),
        Some("private-name") => check("private-name", &mut |_, err| rail_private_name::main(rest, &repo, err)),
        Some("retired-word") => check("retired-word", &mut |_, err| rail_scope::retired_word(rest, &repo, err)),
        Some("hardcode") => check("hardcode", &mut |_, err| rail_scope::hardcode(rest, &repo, err)),
        // `--readers` is a question, not a check: its answer is never turned.
        Some("hostpath") if rest.first().is_some_and(|mode| mode == "--readers") => hostpath::main(rest, &repo, global, stdin, err),
        Some("hostpath") => check("hostpath", &mut |_, err| hostpath::main(rest, &repo, global, stdin, err)),
        Some("upstream-tips") => upstream::main(rest, &repo, global, err),
        Some("shared-history") => history::with_modes(rest, &repo, stdin, err, &history::push_argv, Some(global)),
        Some("push-land") => check("push-land", &mut |_, err| rail_push::push_land(rest, &repo, global, stdin, err)),
        Some("lease-fence") => rail_push::lease_fence(rest, &repo, global, custody_root, stdin, err),
        Some("push-tests") => check("push-tests", &mut |_, err| rail_push::push_tests(rest, &repo, global, stdin, err)),
        Some("authorship") => check("authorship", &mut |out, err| rail_push::land_authorship(rest, &repo, global, out, err)),
        Some("turned-down") => turned::main(rest, &repo, global, stdin, err),
        Some("trailer") => check("trailer", &mut |_, err| trailer::main(rest, &repo, global, err)),
        Some("commit-message") => check("commit-message", &mut |_, err| provenance::main("commit-message", rest, &repo, global, err)),
        Some("record-provenance") => provenance::main("record-provenance", rest, &repo, global, err),
        Some("commit-note") => commit_note::main(rest, &repo, out, err),
        Some("install") => install::main(rest, estate, global, out, err),
        Some("regressions") => regressions::main(rest, estate, global, out, err),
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
