//! `fleet notary SHA [--repo CHECKOUT] [--json]`: read an existing land rung's NOTARY receipt; write and sign nothing (gen3
//! fleetd/notary.py over land/pushhook/verdictstore.py's names). A receipt records what an executor observed pass through
//! it, not that the work is right. The store is the push rung's: `<git common dir>/fleet-push-verdicts/<sha>.json`, its MAC
//! keyed by the host's `<fab home>/_global/push-verdict.key` (0600, the reader's own uid, at least 32 bytes).
//!
//! States, as gen3's `read`: `absent` (no record), `unaltered` (the MAC and the tree hold), `altered` (a present but bad,
//! untyped or wrongly anchored record, a symlink or a directory where the record should be), `unreadable` (an I/O failure,
//! or no key to check it with). One departure, named: gen3's `--json` over an `unreadable` record with no key passed the
//! parsed record to `json.loads` and raised; here its values are printed.

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use std::path::{Path, PathBuf};

pub use fleetd_infra::notary_receipt::{is_sha, line, read, Read};

pub const USAGE: &str = "usage: fleet notary SHA [--repo CHECKOUT] [--json]";

/// gen3 `serve(args, cwd)`: the words after `notary`, the caller's working directory, and the fab home the key lives under.
pub fn serve(args: &[String], cwd: Option<&str>, fab_home: &Path) -> CliAnswer {
    let refuse = |why: String| CliAnswer::refuse(2, format!("notary: {why}\n{USAGE}"));
    let (mut sha, mut repo, mut as_json, mut extra) = (None, None, false, Vec::new());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--repo" => match args.get(i + 1).filter(|v| !v.starts_with('-')) {
                Some(v) => {
                    repo = Some(v.clone());
                    i += 1;
                }
                None => return refuse("argument --repo: expected one argument".into()),
            },
            w if w.starts_with("--repo=") => repo = Some(w["--repo=".len()..].to_owned()),
            w if sha.is_none() && !w.starts_with('-') => sha = Some(w.to_owned()),
            w => extra.push(w.to_owned()),
        }
        i += 1;
    }
    if !extra.is_empty() {
        return refuse(format!("unrecognized arguments: {}", extra.join(" ")));
    }
    let Some(sha) = sha else { return refuse("the following arguments are required: sha".into()) };
    if !is_sha(&sha) {
        return refuse("SHA must be forty or sixty four hexadecimal characters".into());
    }
    let base = repo
        .or_else(|| cwd.filter(|c| !c.is_empty()).map(str::to_owned))
        .or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()));
    let repository = base.map(PathBuf::from).map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let Some(repository) = repository.filter(|p| p.is_dir()) else {
        return CliAnswer::refuse(2, "notary: repository is not a directory".into());
    };
    let got = read(&repository, &sha, fab_home);
    let rc = if matches!(got.state, "unaltered" | "absent") { 0 } else { 1 };
    if as_json {
        let mut body = vec![("receipt".to_owned(), PyJson::Str(got.state.into()))];
        match (&got.raw, &got.record) {
            (Some(raw), _) => body.push(("values".into(), pyjson::loads(raw).unwrap_or(PyJson::Null))),
            (None, Some(record)) => body.push(("values".into(), record.clone())),
            (None, None) => body.push(("why".into(), PyJson::Str(got.reason.clone()))),
        }
        return CliAnswer::out(rc, vec![pyjson::dumps_spaced_utf8(&PyJson::Object(body))]);
    }
    CliAnswer::out(rc, vec![line(&got)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_is_gen3s_pattern() {
        assert!(is_sha(&"a".repeat(40)) && is_sha(&"0".repeat(64)));
        for bad in ["", &"A".repeat(40), &"a".repeat(41), &"g".repeat(40)] {
            assert!(!is_sha(bad), "{bad}");
        }
    }
}
