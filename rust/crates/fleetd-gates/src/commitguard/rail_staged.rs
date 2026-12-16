//! Shared managed invocation of Gen3's staged rail checks.
//! As in the original rungs, bad invocation is a visible skipped check, not a finding.
use super::{
    git::Repo, rail_change_note, rail_help_companion, rail_runner_manifest, rail_seam_declare,
};
use std::io::Write;

pub(super) enum Rung {
    Runner,
    Seam,
    Note,
    Help,
}

impl Rung {
    pub(super) fn run(
        self,
        args: &[String],
        mut repo: Repo,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> i32 {
        let (name, check) = match self {
            Self::Runner => ("runner-manifest", "runner-manifest"),
            Self::Seam => ("seam-declare", "seam-declaration"),
            Self::Note => ("change-note", "change-note"),
            Self::Help => ("help-companion", "help-companion"),
        };
        let mut skip = |why: &str| {
            let _ = writeln!(
                err,
                "[fab {name}] WARNING: {why} -- the staged {check} check was NOT taken"
            );
            0
        };
        let mut args = args.iter();
        let mut staged = false;
        let mut root = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--staged" => staged = true,
                "--root" if args.len() != 0 => root = args.next(),
                "-h" | "--help" => {
                    let _ = writeln!(
                        out,
                        "usage: fleetd commit-guard {name} --staged [--root PATH]"
                    );
                    return 0;
                }
                _ => return skip(&format!("{arg:?} is not an argument this rung takes")),
            }
        }
        if !staged {
            return skip("no --staged was given");
        }
        if let Some(path) = root {
            repo.root.push(path);
        }
        match self {
            Self::Runner => rail_runner_manifest::run_staged(&repo, err),
            Self::Seam => rail_seam_declare::run_staged(&repo, err),
            Self::Note => rail_change_note::run_staged(&repo, err),
            Self::Help => rail_help_companion::run_staged(&repo, err),
        }
    }
}

#[cfg(test)]
pub(super) fn invoke(
    repo: &Repo,
    verb: &str,
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut argv = vec![verb.to_owned()];
    argv.extend_from_slice(args);
    super::run_in(
        repo,
        &argv,
        &repo.root,
        &repo.root,
        &mut std::io::empty(),
        out,
        err,
    )
}

#[cfg(test)]
#[test]
fn rail_commands_handle_help_and_incomplete_invocations_without_git() {
    let repo = Repo::at("/nonexistent-staged-check");
    for verb in [
        "runner-manifest",
        "seam-declare",
        "change-note",
        "help-companion",
    ] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            invoke(&repo, verb, &["--help".into()], &mut out, &mut err),
            0
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains(&format!("{verb} --staged")));
        assert!(err.is_empty());
        for args in [vec![], vec!["--staged".into(), "--root".into()]] {
            let mut err = Vec::new();
            assert_eq!(invoke(&repo, verb, &args, &mut Vec::new(), &mut err), 0);
            let warning = String::from_utf8(err).unwrap();
            assert!(
                warning.starts_with(&format!("[fab {verb}] WARNING:")),
                "{warning}"
            );
            assert!(warning.ends_with("check was NOT taken\n"), "{warning}");
        }
    }
}
