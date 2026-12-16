//! `fleet cmd <sid> [--model M] [--json]` (duty 1): the pasteable resume line for one catalog session, ported from
//! gen3's Rust arm (fleet-rebuild a760f49072 rust/crates/fleetd-bin/src/cli_cmd.rs) onto gen5's seams: the catalog is
//! [`crate::sessioncat`]'s one `cv ls` read, the settings duty 11's fold, and a shape Python would crash on is refused
//! by name, never answered with a guess.
//!
//! gen3 `fleetd/sessions/verbs.py` `cmd_verb` over `fleetd/sessions/catalog.py`:
//! - `parse` with valued `("--model",)` and flags `("--json",)`: a help word or a valued flag without its one value is
//!   the usage refusal (exit 2; lifted to stdout exit 0 by the front's `as_help` when help was asked), an unknown `--`
//!   word is gen3's `NotMoved` (exit 2);
//! - one positional only, the sid; `catalog.resolve` (6-character floor, exact id then unique prefix);
//! - `catalog.resume_line`: the `env -u ...` prefix, `codex resume` for a codex row, `claude [--model M] --resume <sid>`
//!   else, and `cd <cwd> && ` when the row's cwd is a directory;
//! - `--json` answers `{"cmd": line, "sid": id}` (`json.dumps(indent=2, sort_keys=True)`).

use crate::sessioncat::{self, Res};
use fleetd_infra::argv::{verb_parse, VerbStop};
use fleetd_infra::duty::CliAnswer;
use serde_json::json;
use std::path::Path;

/// sessions/verbs.py `cmd_verb`'s usage refusal.
pub const USAGE: &str = "usage: fleet cmd <sid> [--model M] [--json]";

/// `fleet cmd ...`: `args` the words after the verb; `global`/`state_root` are this front's estate paths.
pub fn serve(global: &Path, state_root: &Path, args: &[String]) -> CliAnswer {
    let (words, flags) = match verb_parse(args, &["--model"], &["--json"]) {
        Ok(parsed) => parsed,
        Err(VerbStop::Usage(_)) => return CliAnswer::refuse(2, USAGE.to_string()),
        Err(VerbStop::NotServed(word)) => {
            return CliAnswer { lines: Vec::new(), notes: vec![format!("{word} is not served here")], rc: 2 }
        }
    };
    if words.len() != 1 {
        return CliAnswer::refuse(2, USAGE.to_string());
    }
    let settings = crate::server::FleetSettings::new(global, state_root);
    let row = match sessioncat::resolve(&settings, global, &words[0]) {
        Res::Row(row) => row,
        Res::Why(why) => return CliAnswer::refuse(1, format!("fleet cmd: {}", sessioncat::cv_why(&why))),
        Res::Defer(why) => return sessioncat::defer("cmd", why),
    };
    let model = flags.get("--model").and_then(|value| value.as_deref());
    let line = sessioncat::resume_line(&row, model);
    if flags.contains_key("--json") {
        let doc = json!({"cmd": line, "sid": row.get("id").cloned().unwrap_or(serde_json::Value::Null)});
        let text = fleetd_infra::pyjson::dumps_value(&doc, Some(2), true);
        return CliAnswer::out(0, text.split('\n').map(str::to_owned).collect());
    }
    CliAnswer::out(0, vec![line])
}

/// Whether `fleet cmd` writes: it never does.
pub fn writes(_args: &[&str]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("fleetd-cmd-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn help_and_bare_answer_the_usage_refusal() {
        let d = dir("usage");
        for argv in ["", "--help", "sid1 sid2", "--model"] {
            let a = serve(&d, &d, &words(argv));
            assert_eq!(a.rc, 2, "{argv:?}");
            assert_eq!(a.notes, vec![USAGE.to_string()], "{argv:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn help_is_lifted_to_the_usage_line() {
        let d = dir("lift");
        let argv = words("--help");
        let lifted = serve(&d, &d, &argv).as_help(&argv);
        assert_eq!(lifted.rc, 0);
        assert_eq!(lifted.lines, vec![USAGE.to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_flag_is_not_served() {
        let d = dir("unknown");
        let a = serve(&d, &d, &words("sid1 --bogus"));
        assert_eq!(a.rc, 2);
        assert_eq!(a.notes, vec!["--bogus is not served here".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
