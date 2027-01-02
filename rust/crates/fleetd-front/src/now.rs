//! `fleet now carry` (duty 1: ledger rows `invocation:routes:fleet now*` name 01-front-router).

use fleetd_infra::argv::{verb_parse, VerbStop};
use fleetd_infra::duty::CliAnswer;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet now carry --transcript T [--session S] [--seat X] [--whole] [--recover]";

/// `fleet now carry` with the request's caller seat name.
pub(crate) fn answer(global: &Path, _state_root: &Path, _request: &Map<String, Value>, caller: Option<&str>, args: &[String]) -> CliAnswer {
    match args.split_first() {
        Some((verb, rest)) if verb == "carry" => carry(global, caller, rest),
        _ => usage(),
    }
}

/// verbs.py `refused(now.USAGE)`: the usage, one note per line, exit 2.
fn usage() -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: USAGE.split('\n').map(str::to_owned).collect(), rc: 2 }
}

/// carry.py `ring`: the recorder's working-set ring for `session`, the file the compaction hook reads.
fn ring(global: &Path, session: &str) -> PathBuf {
    let key: String = session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(80).collect();
    global.join(".state").join("reflex-state").join(key).join("working-set.jsonl")
}

fn carry(global: &Path, caller: Option<&str>, rest: &[String]) -> CliAnswer {
    let valued = ["--transcript", "--session", "--seat"];
    let switches = ["--no-ledger", "--capture", "--print", "--kept", "--whole", "--recover"];
    let flags = match verb_parse(rest, &valued, &switches) {
        Ok((words, flags)) if words.is_empty() && !flags.contains_key("--capture") && !flags.contains_key("--kept") => flags,
        Ok(_) | Err(VerbStop::Usage(_)) => return CliAnswer::refuse(2, USAGE.into()),
        Err(VerbStop::NotServed(word)) => return CliAnswer::refuse(2, format!("{word} is not served here")),
    };
    let value = |k: &str| flags.get(k).and_then(Option::as_deref).filter(|s| !s.is_empty());
    let Some(transcript) = value("--transcript") else {
        return CliAnswer::refuse(2, "fleet now carry: --transcript is required".into());
    };
    let ring = value("--session").map(|s| ring(global, s));
    let options = fleetd_seats::carry::CarryOptions {
        transcript: Path::new(transcript),
        ring: ring.as_deref(),
        seat: value("--seat").or(caller),
        recover: flags.contains_key("--recover"),
        git_exe: None,
        git_budget_ms: fleetd_seats::carry::GIT_BUDGET_MS,
    };
    match fleetd_seats::carry::render_block(&options) {
        Ok(text) => CliAnswer::out(0, text.lines().map(str::to_owned).collect()),
        Err(err) => CliAnswer::refuse(1, format!("fleet now carry: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_key_is_carry_py_regex() {
        let p = ring(Path::new("/g"), "a/b é");
        assert_eq!(p, Path::new("/g/.state/reflex-state/a_b__/working-set.jsonl"));
    }
}
