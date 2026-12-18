
use std::io::Write;

use super::git::{self, Repo};

#[cfg(test)]
#[path = "rail_scope_tests.rs"]
mod tests;

pub const REGISTRIES: [&str; 4] = ["fab/defaults/settings.json", "fab/defaults/settings.d/", "fleet/defaults/settings.json", "fleet/defaults/settings.d/"];
pub const DEFAULT_LEDGER: &str = ".fab/retired-words.json";
const DEFAULT_REPO_RUNG_FILE: &str = ".fleet/hardcode-rung.json";

fn shipped(path: &str, rel: &str) -> bool {
    if path.ends_with('/') { rel.starts_with(path) } else { rel == path }
}

fn retirement_policy_path(path: &str, ledger: &str) -> bool {
    path == ledger || ["fab/", "fleet/"].into_iter().any(|package| {
        path.strip_prefix(package).is_some_and(|rel| {
            rel == "retired_word.py" || rel.starts_with("defaults/settings.d/retired_word.")
        })
    })
}

pub(super) fn validated_inactive_binding(raw: &[u8]) -> Result<(), String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Binding {
        schema: u64,
        enabled: bool,
        words: Vec<serde_json::Value>,
        ratchet_file: serde_json::Value,
        baseline: serde_json::Value,
    }
    let b: Binding = serde_json::from_slice(raw)
        .map_err(|_| "retired-word binding is unreadable or invalid; participation UNKNOWN")?;
    if b.enabled {
        return Err("retired-word binding is enabled; the retirement ratchet has no native check".into());
    }
    if b.schema != 1 || !b.words.is_empty() || !b.ratchet_file.is_null() || !b.baseline.is_null() {
        return Err("retired-word binding is not a complete inactive binding; participation UNKNOWN".into());
    }
    Ok(())
}

/// The paths among `wanted` the index or HEAD carries; Err when either cannot be read.
pub fn carried(repo: &Repo, wanted: &[&str]) -> Result<Vec<String>, String> {
    carried_where(repo, wanted, |rel| wanted.iter().any(|w| shipped(w, rel)))
}

pub(super) fn retirement_footprint(repo: &Repo, ledger: &str) -> Result<Vec<String>, String> {
    carried_where(repo, &[ledger, "fab/retired_word.py", "fleet/retired_word.py", "fab/defaults/settings.d/", "fleet/defaults/settings.d/"],
        |rel| retirement_policy_path(rel, ledger))
}

fn carried_where(repo: &Repo, wanted: &[&str], matches: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = git::index_blobs(repo)?.keys().map(|k| git::rel(k)).filter(|r| matches(r)).collect();
    if repo.git(&["rev-parse", "--verify", "-q", "HEAD"]).ok() {
        let tops: Vec<String> = wanted.iter().map(|w| w.trim_end_matches('/').to_owned()).collect();
        let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "--name-only", "HEAD", "--"];
        args.extend(tops.iter().map(String::as_str));
        let o = repo.git(&args);
        if !o.ok() {
            return Err(format!("git ls-tree HEAD failed: {}", git::show(o.err_text().as_bytes())));
        }
        found.extend(o.out.split(|b| *b == 0).filter(|r| !r.is_empty()).map(git::rel).filter(|r| matches(r)));
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// `fleetd commit-guard retired-word --staged [--ledger PATH] [--binding-enabled 0|1]`.
pub fn retired_word(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    const TAG: &str = "[fab retired-word]";
    let (mut staged, mut ledger, mut enabled, mut stray) = (false, DEFAULT_LEDGER.to_owned(), Some(false), false);
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--ledger" => ledger = it.next().cloned().unwrap_or_default(),
            "--binding-enabled" => enabled = match it.next().map(String::as_str) { Some("0") => Some(false), Some("1") => Some(true), _ => None },
            _ => stray = true,
        }
    }
    let Some(enabled) = enabled.filter(|_| staged && !stray && !ledger.is_empty()) else {
        let _ = writeln!(err, "usage: fleetd commit-guard retired-word --staged [--ledger PATH] [--binding-enabled 0|1]");
        return 2;
    };
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    if enabled {
        let _ = writeln!(err, "{TAG} REFUSED: this repository's installed retired-word binding is ENABLED, and the retirement ratchet has no native port; the commit is not judged, so it is refused rather than passed");
        return 2;
    }
    match retirement_footprint(&repo, &ledger) {
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: retirement participation is UNKNOWN — {e}");
            2
        }
        Ok(found) if !found.is_empty() => {
            let _ = writeln!(err, "{TAG} REFUSED: this repository is enrolled in the retirement ratchet ({} is in the index or HEAD), which has no native port; the commit is not judged, so it is refused rather than passed", git::show(found[0].as_bytes()));
            2
        }
        Ok(_) => {
            let _ = writeln!(err, "NOT_ENROLLED; retirement NOT checked; no retirement policy in base or index");
            0
        }
    }
}

/// `fleetd commit-guard hardcode --staged [--repo-rung-file PATH]`.
pub fn hardcode(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    const TAG: &str = "[fab hardcode]";
    let (mut staged, mut rung_file, mut stray) = (false, DEFAULT_REPO_RUNG_FILE.to_owned(), false);
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--repo-rung-file" => rung_file = it.next().cloned().unwrap_or_default(),
            _ => stray = true,
        }
    }
    if !staged || stray {
        let _ = writeln!(err, "usage: fleetd commit-guard hardcode --staged [--repo-rung-file PATH]");
        return 2;
    }
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    let check_repo = Repo { root: top.clone(), env: repo.env.clone() };
    let mut wanted: Vec<&str> = REGISTRIES.to_vec();
    if !rung_file.is_empty() {
        wanted.push(rung_file.as_str());
    }
    match carried(&check_repo, &wanted) {
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: whether this tree ships a settings registry is UNKNOWN — {e}");
            2
        }
        Ok(found) if !found.is_empty() => {
            let first = &found[0];
            if !rung_file.is_empty() && first == &rung_file {
                let _ = writeln!(err, "{TAG} REFUSED: this repository declares its own hardcode rung ({}), which has no native port; the commit is not judged, so it is refused rather than passed", git::show(first.as_bytes()));
            } else {
                let _ = writeln!(err, "{TAG} REFUSED: this tree ships a settings registry ({}), where an added hardcode refuses, and the hardcode rung has no native port; the commit is not judged, so it is refused rather than passed", git::show(first.as_bytes()));
            }
            2
        }
        Ok(_) => 0,
    }
}
