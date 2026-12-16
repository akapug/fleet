//! gen3 `fire/stops.py`: a person's stop (C2).
//!
//! A stop is a file under `<home>/stops/active/` and a row in the sealed stops ledger. It names ONE trajectory, a TREE
//! (that trajectory and everything under it, including children made after the stop), or ALL. `covering` is the first
//! thing a step reads; a step under a stop takes nothing, in any process, across restarts, until a person lifts it.
//!
//! THE TWO FAIL-CLOSED PROPERTIES, which are the whole point of the module:
//! - AN UNREADABLE STOP FILE IS STILL A STOP. gen3 reports it as `{scope:"all", why:"an unreadable stop file holds
//!   everything"}` — a corrupt file must never read as "no stop", or corruption would silently unstop everything.
//! - NOTHING INSIDE A TRAJECTORY CAN STOP OR LIFT. `FLEET_FIRE_TRAJECTORY` in this process or ANY ancestor (read from
//!   /proc) refuses both, so nothing a trajectory evokes can halt the fire home or lift its own stop.
//!
//! WHAT IS NOT PORTED, named: gen3's `person_present` (stdin and stdout both a tty) is the weakest test in the file, by
//! its own docstring, and the stronger door it names — a typed owner grant — is not built there either. This port takes
//! `person` as a PARAMETER, so a caller decides and a test can answer without a terminal. Wiring the real tty check is
//! the caller's, and the grant is nobody's yet. NO CALLER EXISTS YET: outside this module's parity test nothing calls
//! `stop`, `lift`, `covering` or `active`, and `person` is never `Some(true)` on any live path — the only mounted
//! `fleet fire` verb is `list`. A future caller must compute gen3's stdin-and-stdout-tty answer itself.

use crate::fire_store::{make_private, map_of, write_private_json, Home, TRAJ_ENV};
use fleetd_infra::json;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// gen3 `SCOPES`.
pub const SCOPES: [&str; 3] = ["one", "tree", "all"];

/// The stops folders, created private (0700) on demand: `(active, lifted)`.
pub fn dirs(home: &Home<'_>) -> Result<(PathBuf, PathBuf), String> {
    let active = home.root().join("stops").join("active");
    let lifted = home.root().join("stops").join("lifted");
    for dir in [&active, &lifted] {
        make_private(dir).map_err(|e| format!("{} did not create ({e})", dir.display()))?;
    }
    Ok((active, lifted))
}

/// gen3 `ledger`: the sealed stops ledger beside the folders.
pub fn ledger_path(home: &Home<'_>) -> PathBuf {
    home.root().join("stops").join("ledger.jsonl")
}

/// gen3 `active`: every active stop, with an unreadable file kept as a stop that holds EVERYTHING.
pub fn active(home: &Home<'_>) -> Result<Vec<Map<String, Value>>, String> {
    let (active, _) = dirs(home)?;
    let mut names: Vec<String> = match std::fs::read_dir(&active) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect(),
        Err(e) => return Err(format!("{} did not read ({e})", active.display())),
    };
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let path = active.join(&name);
        let read = fleetd_infra::fs::read_regular(&path)
            .ok()
            .and_then(|b| json::decode::<Value>(&b).ok());
        match read {
            Some(Value::Object(rec)) => out.push(rec),
            // FAIL CLOSED: an unreadable stop file is still a stop, and one that holds everything.
            _ => out.push(map_of([
                ("id", Value::String(name.trim_end_matches(".json").to_owned())),
                ("scope", Value::String("all".into())),
                ("why", Value::String("an unreadable stop file holds everything".into())),
                ("by", Value::String("?".into())),
            ])),
        }
    }
    Ok(out)
}

/// gen3 `covering`: the active stops that hold `tid`, empty when none.
///
/// A tree stop holds a child made AFTER it, which is why the parent chain is walked. `parents` is `{id: parent}` from
/// records the caller already loaded, so a page of a thousand rows walks memory instead of re-reading a record each.
pub fn covering(
    home: &Home<'_>,
    tid: &str,
    current: Option<&[Map<String, Value>]>,
    parents: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Vec<Map<String, Value>>, String> {
    let owned;
    let stops: &[Map<String, Value>] = match current {
        Some(s) => s,
        None => {
            owned = active(home)?;
            &owned
        }
    };
    if stops.is_empty() {
        return Ok(Vec::new());
    }
    let mut line: Option<Vec<String>> = None;
    if stops.iter().any(|s| s.get("scope").and_then(Value::as_str) == Some("tree")) {
        line = Some(match parents {
            Some(by_id) => {
                let mut chain = vec![tid.to_owned()];
                let mut seen = std::collections::BTreeSet::new();
                let mut cur = by_id.get(tid).cloned();
                while let Some(name) = cur {
                    if !seen.insert(name.clone()) {
                        break;
                    }
                    chain.push(name.clone());
                    cur = by_id.get(&name).cloned();
                }
                chain
            }
            None => {
                let mut chain = vec![tid.to_owned()];
                chain.extend(home.ancestors(tid));
                chain
            }
        });
    }
    let mut out = Vec::new();
    for s in stops {
        match s.get("scope").and_then(Value::as_str) {
            Some("all") => out.push(s.clone()),
            Some("one") if s.get("target").and_then(Value::as_str) == Some(tid) => out.push(s.clone()),
            Some("tree") => {
                let target = s.get("target").and_then(Value::as_str).unwrap_or("");
                if line.as_ref().is_some_and(|l| l.iter().any(|x| x == target)) {
                    out.push(s.clone());
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// gen3 `inside_trajectory`: the id this process runs under (its own environment, or any ancestor's), else `""`.
pub fn inside_trajectory(environ: Option<&std::collections::BTreeMap<String, String>>, pid: Option<u32>) -> String {
    if let Some(env) = environ {
        if let Some(v) = env.get(TRAJ_ENV).filter(|v| !v.is_empty()) {
            return v.clone();
        }
    } else if let Ok(v) = std::env::var(TRAJ_ENV) {
        if !v.is_empty() {
            return v;
        }
    }
    let marker = format!("{TRAJ_ENV}=");
    for env in ancestor_environs(pid.unwrap_or_else(std::process::id)) {
        for item in env.split(|b| *b == 0) {
            if let Ok(text) = std::str::from_utf8(item) {
                if let Some(v) = text.strip_prefix(&marker) {
                    if !v.is_empty() {
                        return v.to_owned();
                    }
                }
            }
        }
    }
    String::new()
}

/// gen3 `_ancestor_envs`: this process's own and each ancestor's environment, while it reads.
fn ancestor_environs(mut pid: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    while pid > 1 && seen.insert(pid) {
        // A /proc entry is a kernel interface, not a file this process owns, and there is no fleetd-infra
        // reader for another process's environ; an unreadable entry means the ancestor is gone.
        // fail-open-allow: reading another process's kernel state; gone means the walk ends, not an error
        let env = match std::fs::read(format!("/proc/{pid}/environ")) {
            Ok(b) => b,
            Err(_) => break,
        };
        out.push(env);
        // fail-open-allow: as above; a process that exited mid-walk has no parent to find.
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => s,
            Err(_) => break,
        };
        // The stat line's comm can hold spaces and parens: the parent is the field after the LAST ')'.
        let after = match stat.rsplit_once(')') {
            Some((_, a)) => a,
            None => break,
        };
        let ppid = after.split_whitespace().nth(1).and_then(|s| s.parse::<u32>().ok());
        match ppid {
            Some(p) => pid = p,
            None => break,
        }
    }
    out
}

/// gen3 `stop`: place a stop. Refused from a process that runs under a trajectory — a person's act.
pub fn stop(
    home: &Home<'_>,
    scope: &str,
    target: &str,
    by: &str,
    why: &str,
    environ: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Map<String, Value>, String> {
    let under = inside_trajectory(environ, None);
    if !under.is_empty() {
        return Err(format!(
            "refused: this process runs under trajectory {under}, and a stop is a person's act; a trajectory cannot \
             place one, nor can anything it evokes"
        ));
    }
    if !SCOPES.contains(&scope) {
        return Err(format!("a stop's scope is one of {}", SCOPES.join(", ")));
    }
    if scope != "all" {
        home.load(target).map_err(|_| format!("no trajectory {target:?} on this box (fleet fire list)"))?;
    }
    let (active_dir, _) = dirs(home)?;
    let sid = format!("s{}-{}", stop_id_stamp(&home.stamp()), home.machine_token(2));
    let rec = map_of([
        ("id", Value::String(sid.clone())),
        ("scope", Value::String(scope.to_owned())),
        ("target", if scope != "all" { Value::String(target.to_owned()) } else { Value::Null }),
        ("by", Value::String(by.to_owned())),
        ("why", Value::String(why.to_owned())),
        ("at", Value::String(home.stamp())),
    ]);
    write_private_json(&active_dir.join(format!("{sid}.json")), &rec, "the stop")?;
    let mut row = rec.clone();
    row.insert("kind".into(), Value::String("stop".into()));
    home.append_row(&ledger_path(home), &row)?;
    for tid in targets(home, scope, target) {
        let data = map_of([
            ("stop", Value::String(sid.clone())),
            ("scope", Value::String(scope.to_owned())),
            ("by", Value::String(by.to_owned())),
            ("why", Value::String(why.to_owned())),
        ]);
        let _ = home.log(&tid, "stop", &data);
    }
    Ok(rec)
}

/// gen3 `lift`: move a stop out of active, refusing anything inside a trajectory and anything with no person.
pub fn lift(
    home: &Home<'_>,
    sid: &str,
    by: &str,
    why: &str,
    environ: Option<&std::collections::BTreeMap<String, String>>,
    person: Option<bool>,
) -> Result<Map<String, Value>, String> {
    let under = inside_trajectory(environ, None);
    if !under.is_empty() {
        return Err(format!(
            "refused: this process runs under trajectory {under}, and a trajectory cannot lift a stop, nor can anything \
             it evokes"
        ));
    }
    if person != Some(true) {
        return Err(format!(
            "refused: a stop is lifted by a person at a terminal (stdin and stdout a tty); this process has none. Ask a \
             person to run `fleet fire lift {sid} --by NAME`"
        ));
    }
    if by.is_empty() {
        return Err("refused: name the person who lifts it (--by NAME)".to_owned());
    }
    if sid.is_empty() || sid.starts_with('.') || sid.contains(['/', '\\', '\0']) || sid.contains("..") {
        return Err(format!("invalid stop id {sid}"));
    }
    let (active_dir, lifted_dir) = dirs(home)?;
    let src = active_dir.join(format!("{sid}.json"));
    let rec = fleetd_infra::fs::read_regular(&src)
        .ok()
        .and_then(|b| json::decode::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| format!("no active stop {sid} (fleet fire stops)"))?;
    let mut lifted = rec.clone();
    let at = home.stamp();
    lifted.insert("lifted_by".into(), Value::String(by.to_owned()));
    lifted.insert("lifted_why".into(), Value::String(why.to_owned()));
    lifted.insert("lifted_at".into(), Value::String(at.clone()));
    write_private_json(&lifted_dir.join(format!("{sid}.json")), &lifted, "the stop")?;
    // The file MOVES out of active; nothing is deleted.
    std::fs::rename(&src, lifted_dir.join(format!("{sid}.json.moved")))
        .map_err(|e| format!("the stop file did not move out of active ({e})"))?;
    let row = map_of([
        ("kind", Value::String("lift".into())),
        ("id", Value::String(sid.to_owned())),
        ("by", Value::String(by.to_owned())),
        ("why", Value::String(why.to_owned())),
        ("at", Value::String(at)),
    ]);
    home.append_row(&ledger_path(home), &row)?;
    let scope = rec.get("scope").and_then(Value::as_str).unwrap_or("").to_owned();
    let target = rec.get("target").and_then(Value::as_str).unwrap_or("").to_owned();
    for tid in targets(home, &scope, &target) {
        let data = map_of([
            ("stop", Value::String(sid.to_owned())),
            ("by", Value::String(by.to_owned())),
            ("why", Value::String(why.to_owned())),
        ]);
        let _ = home.log(&tid, "lift", &data);
    }
    Ok(lifted)
}

fn targets(home: &Home<'_>, scope: &str, target: &str) -> Vec<String> {
    match scope {
        "one" => vec![target.to_owned()],
        "tree" => home.subtree(target),
        _ => home.ids(),
    }
}

/// gen3's stop id stamp: the Fleet timestamp with `:` and `-` dropped, first 15 characters, after an `s`.
fn stop_id_stamp(stamp: &str) -> String {
    stamp.chars().filter(|c| *c != ':' && *c != '-').take(15).collect()
}
