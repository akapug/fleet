//! `cli.run` for `fleet map`, served by the resident in-memory word index (`super::MapIndex`) —
//! gen4 `cli_map.rs` ported into duty 11's fleetd-store. Gen4 deferred index reads to a Python front
//! beside it (`op_not_native`); gen5 has no Python front, so every form — `<query...>`, `--source`,
//! `--budget`, `--project`, `--region`, `--json`, `--trailhead`, `--regions` — answers natively.
//! The one argv-law divergence, named: a non-ASCII `--budget` value was `op_not_native` on gen4
//! (the Python `int()` read it); here it is the same refusal every other non-digit value gets,
//! `fleet map: --budget takes a line count`.

use std::sync::Arc;

use fleetd_infra::duty::CliAnswer;

use super::{canon, MapIndex};

/// agentmap.py `USAGE`.
pub(crate) const USAGE: &str = "usage: fleet map <query...> [--budget N] [--source S]... [--project P] [--region project:P|lanes:P] [--json]\n       fleet map --trailhead [PROJECT] [--json] | fleet map --regions [--project P] [--json]\nThe agent map: one wide, shallow net over the store, the task ledger, journals, docs, trunk commits, chat rooms, cv\ntranscripts and the verbs. Addresses only, one line per hit, grouped by source with a count; a source it can't read\nprints UNKNOWN with the reason. Drill in by address: fleet store get, fab task show, Read <path> at <line>,\ngit -C <repo> show <sha>, fleet chat read --id, cv show <id>, fleet <verb> --help. Budgets are settings: map.budget_lines, map.cap.<source>, map.wall_budget_s.";
/// agentmap.py `_VALUED`.
const VALUED: &[&str] = &["--budget", "--source", "--project", "--region"];

/// `cli_run::asks_help`: a `-h` or `--help` anywhere in the words.
fn asks_help(words: &[String]) -> bool {
    words.iter().any(|w| w == "-h" || w == "--help")
}

fn refuse(note: String) -> CliAnswer {
    CliAnswer::refuse(2, note)
}

fn usage_rc2() -> CliAnswer {
    CliAnswer {
        lines: Vec::new(),
        notes: vec![USAGE.to_string()],
        rc: 2,
    }
}

fn usage_rc0() -> CliAnswer {
    CliAnswer {
        lines: USAGE.split('\n').map(String::from).collect(),
        notes: Vec::new(),
        rc: 0,
    }
}

/// `map_verb` + `agentmap.serve` against the resident `MapIndex`. `args` are the words after `map`;
/// `cwd` is the caller's working directory (empty: no project inference).
pub(crate) fn handle(index: &Arc<MapIndex>, args: &[String], cwd: &str) -> CliAnswer {
    if asks_help(args) {
        return usage_rc0();
    }
    let mut rest: Vec<&str> = Vec::new();
    let mut budget: Option<usize> = None;
    let mut project: Option<String> = None;
    let mut region: Option<String> = None;
    let mut srcs: Vec<String> = Vec::new();
    let (mut trail, mut regs, mut as_json) = (false, false, false);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            rest.extend(args[i + 1..].iter().map(String::as_str));
            break;
        }
        if VALUED.contains(&a) {
            let Some(v) = args.get(i + 1) else {
                return refuse(format!("fleet map: {a} needs a value"));
            };
            match a {
                "--budget" => {
                    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                        return refuse("fleet map: --budget takes a line count".into());
                    }
                    match v.parse::<usize>() {
                        Ok(n) => budget = Some(n),
                        Err(_) => return refuse("fleet map: --budget takes a line count".into()),
                    }
                }
                "--source" => srcs.push(v.clone()),
                "--region" => region = Some(v.clone()),
                "--project" => project = Some(v.clone()),
                _ => {}
            }
            i += 2;
            continue;
        }
        match a {
            "--json" => as_json = true,
            "--trailhead" => trail = true,
            "--regions" => regs = true,
            _ if a.starts_with("--") => {
                let head = USAGE.split('\n').next().unwrap_or("");
                return refuse(format!("fleet map: unknown flag {a} ({head})"));
            }
            _ => rest.push(a),
        }
        i += 1;
    }

    let q = rest.join(" ");
    if !trail && !regs && q.is_empty() {
        return usage_rc2();
    }

    if project.is_none() && !regs && !cwd.is_empty() {
        project = index.project_for_cwd(cwd);
    }

    if trail {
        let proj = rest.first().map(|s| (*s).to_string()).or(project);
        let Some(proj) = proj.filter(|p| !p.is_empty()) else {
            return refuse(
                "fleet map --trailhead: no project (name one, or stand in a registered checkout)"
                    .into(),
            );
        };
        let res = index.trailhead(&proj);
        let lines = if as_json {
            vec![canon(&res.to_json())]
        } else {
            res.lines
        };
        return CliAnswer::out(0, lines);
    }

    if regs {
        let res = index.regions(project.as_deref());
        let lines = if as_json {
            vec![canon(&res.to_json())]
        } else {
            res.render()
        };
        return CliAnswer::out(0, lines);
    }

    let res = index.query(
        &q,
        budget,
        if srcs.is_empty() { None } else { Some(&srcs) },
        project.as_deref(),
        None,
        region.as_deref(),
    );
    let rc = if res.error.is_some() { 2 } else { 0 };
    let lines = if as_json {
        vec![canon(&res.to_json())]
    } else {
        res.render()
    };
    CliAnswer::out(rc, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    /// An index over an empty estate: argv-law answers never touch it.
    fn index() -> (Arc<MapIndex>, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "fleetd-map-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fg = base.join("home").join("_global");
        std::fs::create_dir_all(&fg).unwrap();
        let index = Arc::new(MapIndex::new(
            fg,
            Some(base.join("chat")),
            None,
            None,
            Some(base.join("state/.state/map")),
        ));
        (index, base)
    }

    #[test]
    fn no_query_is_usage_and_the_argv_law_refuses() {
        let (index, base) = index();
        for w in [
            &[][..],
            &["--json"],
            &["--budget", "3", "--json"],
            &["--"],
            &["--source", "tasks", ""],
        ] {
            let a = handle(&index, &words(w), "");
            assert_eq!((a.lines, a.notes, a.rc), (vec![], vec![USAGE.to_string()], 2), "{w:?}");
        }
        assert_eq!(
            handle(&index, &words(&["--budget"]), "").notes,
            vec!["fleet map: --budget needs a value".to_string()]
        );
        assert_eq!(
            handle(&index, &words(&["--budget", "x"]), "").notes,
            vec!["fleet map: --budget takes a line count".to_string()]
        );
        assert_eq!(
            handle(&index, &words(&["--budget", ""]), "").notes,
            vec!["fleet map: --budget takes a line count".to_string()]
        );
        // gen4 deferred a non-ASCII --budget to the Python front (`op_not_native`); gen5 has no
        // Python front, so it takes the same refusal every other non-digit value gets.
        assert_eq!(
            handle(&index, &words(&["--budget", "\u{b2}"]), "").notes,
            vec!["fleet map: --budget takes a line count".to_string()]
        );
        let a = handle(&index, &words(&["--bogus", "x"]), "");
        assert_eq!(a.rc, 2);
        assert!(
            a.notes[0].starts_with("fleet map: unknown flag --bogus (usage: fleet map <query...>"),
            "{:?}",
            a.notes
        );
        let a = handle(&index, &words(&["x", "-h"]), "");
        assert_eq!((a.lines.len(), a.rc), (USAGE.split('\n').count(), 0));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_query_over_an_empty_estate_answers_with_unknown_sources_not_a_refusal() {
        let (index, base) = index();
        index.warm();
        let a = handle(&index, &words(&["anything", "--json"]), "");
        assert_eq!(a.rc, 0, "{:?}", a.notes);
        assert_eq!(a.lines.len(), 1);
        let doc: serde_json::Value = serde_json::from_str(&a.lines[0]).unwrap();
        assert_eq!(doc.get("schema"), Some(&serde_json::json!(1)));
        let _ = std::fs::remove_dir_all(&base);
    }
}
