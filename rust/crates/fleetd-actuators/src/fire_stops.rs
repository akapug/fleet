//! A stop is a file under `<home>/stops/active/` and a row in the sealed stops ledger. It names ONE trajectory, a TREE
//! (that trajectory and everything under it, including children made after the stop), or ALL. `covering` is the first
//! thing a step reads; a step under a stop takes nothing, in any process, across restarts, until a person lifts it, or
//! until a seat's own stop ends because all the work it holds is over ([`end_finished`]).
//!
//! WHERE A STOP IS WRITTEN: its file, the sealed stops ledger, and the log of each UNFINISHED trajectory it holds whose
//! log is in this store's sealed form. A log the resident jobs write (fire.rs `SealedLedger`, no chain sidecar) is
//! left alone: a row in this form would read there as tampering and end that trajectory.

use crate::fire::FireHome;
use crate::fire_store::{make_private, map_of, write_private_json, Home, TERMINAL, TRAJ_ENV};
use fleetd_infra::fire_stops::{ends_itself, unreadable};
use fleetd_infra::fs::chain;
use fleetd_infra::json;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// How long work under a stop may stand untouched before no loop takes it again ([`end_finished`]).
const OWED_S: i64 = 86_400;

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

pub fn ledger_path(home: &Home<'_>) -> PathBuf {
    home.root().join("stops").join("ledger.jsonl")
}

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
            _ => out.push(unreadable(name.trim_end_matches(".json"))),
        }
    }
    let gone: Vec<_> = standing(home)?.into_iter().filter(|s| out.iter().all(|o| o.get("id") != s.get("id"))).collect();
    out.extend(gone);
    Ok(out)
}

/// The stops the ledger holds and no lift row ended. A home that never placed one has no ledger.
fn standing(home: &Home<'_>) -> Result<Vec<Map<String, Value>>, String> {
    let ledger = ledger_path(home);
    match std::fs::symlink_metadata(&ledger) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        _ => fleetd_infra::fs::read_regular(&ledger)
            .map(|bytes| fleetd_infra::fire_stops::standing(&bytes))
            .map_err(|e| format!("{} did not read ({e})", ledger.display())),
    }
}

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

pub fn stop(
    home: &Home<'_>,
    scope: &str,
    target: &str,
    by: &str,
    why: &str,
    environ: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Map<String, Value>, String> {
    place(home, scope, target, by, why, "person", environ)
}

/// Place a stop. Refused from a process that runs under a trajectory. `placed_by` is "seat" when a seat placed it for
/// itself, with no person at its terminal and none named: such a stop may end by itself ([`end_finished`]).
pub fn place(
    home: &Home<'_>,
    scope: &str,
    target: &str,
    by: &str,
    why: &str,
    placed_by: &str,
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
        ("placed_by", Value::String(placed_by.to_owned())),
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
        note(home, &tid, "stop", &data);
    }
    Ok(rec)
}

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
    let row = map_of([("kind", Value::String("lift".into())), ("by", Value::String(by.to_owned())), ("why", Value::String(why.to_owned()))]);
    let (rec, lifted) = close(home, sid, "lifted", row)?;
    let scope = rec.get("scope").and_then(Value::as_str).unwrap_or("").to_owned();
    let target = rec.get("target").and_then(Value::as_str).unwrap_or("").to_owned();
    for tid in targets(home, &scope, &target) {
        let data = map_of([
            ("stop", Value::String(sid.to_owned())),
            ("by", Value::String(by.to_owned())),
            ("why", Value::String(why.to_owned())),
        ]);
        note(home, &tid, "lift", &data);
    }
    Ok(lifted)
}

type Row = Map<String, Value>;

/// Close stop `sid` with `row` (its kind, by, why): the record kept under lifted/ with `<how>_*` fields, the ledger's row,
/// then the file out of active. Answers the stop and its closed record.
fn close(home: &Home<'_>, sid: &str, how: &str, mut row: Map<String, Value>) -> Result<(Row, Row), String> {
    if sid.is_empty() || sid.starts_with('.') || sid.contains(['/', '\\', '\0']) || sid.contains("..") {
        return Err(format!("invalid stop id {sid}"));
    }
    let (active_dir, lifted_dir) = dirs(home)?;
    let src = active_dir.join(format!("{sid}.json"));
    let held = match std::fs::symlink_metadata(&src) {
        Ok(_) => None,
        // Its file is gone and the ledger still holds it: the row ends it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let row = standing(home)?.into_iter().find(|s| s.get("id").and_then(Value::as_str) == Some(sid));
            Some(row.ok_or_else(|| format!("no active stop {sid} (fleet fire stops)"))?)
        }
        Err(e) => return Err(format!("{} did not read ({e})", src.display())),
    };
    let filed = held.is_none();
    let rec = held.unwrap_or_else(|| {
        fleetd_infra::fs::read_regular(&src)
            .ok()
            .and_then(|b| json::decode::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_else(|| unreadable(sid))
    });
    row.insert("id".into(), Value::String(sid.to_owned()));
    row.insert("at".into(), Value::String(home.stamp()));
    let mut closed = rec.clone();
    for (key, value) in row.iter().filter(|(key, _)| !matches!(key.as_str(), "id" | "kind")) {
        closed.insert(format!("{how}_{key}"), value.clone());
    }
    write_private_json(&lifted_dir.join(format!("{sid}.json")), &closed, "the stop")?;
    // The row comes before the move, so a ledger that refuses it leaves the stop in force, never lifted with no record.
    home.append_row(&ledger_path(home), &row)?;
    // The file MOVES out of active; nothing is deleted.
    if filed {
        std::fs::rename(&src, lifted_dir.join(format!("{sid}.json.moved")))
            .map_err(|e| format!("the stop file did not move out of active ({e})"))?;
    }
    Ok((rec, closed))
}

/// End each seat's stop on one piece of work or one tree whose work is over ([`ends_itself`]): every piece done, failed or
/// declined. A piece nobody touched for [`OWED_S`] is dead, since no loop takes work that old, so it is declined here with a
/// row in its own log. The stop ends by a ledger row of its own kind, "ended", that says why and names the dead work.
/// Nothing is declined while a person's stop, or one on everything, holds any of it. Answers the stops ended.
pub fn end_finished(home: &Home<'_>, jobs: &FireHome) -> Result<Vec<String>, String> {
    // A home where no stop was ever placed gets no folder for being read.
    if !home.root().join("stops/active").exists() && !ledger_path(home).exists() {
        return Ok(Vec::new());
    }
    let stops = active(home)?;
    let mut ended = Vec::new();
    for stop in stops.iter().filter(|s| ends_itself(s)) {
        let field = |key: &str| stop.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        let sid = field("id");
        let held = targets(home, &field("scope"), &field("target"));
        let mut dead = Vec::new();
        let mut over = true;
        for tid in &held {
            let by_a_person = covering(home, tid, Some(&stops), None)?.iter().any(|s| !ends_itself(s));
            match piece(home, jobs, tid) {
                Piece::Over => {}
                Piece::Dead if !by_a_person => dead.push(tid.clone()),
                _ => over = false,
            }
        }
        if !over {
            continue;
        }
        for tid in &dead {
            decline(home, jobs, tid, &sid)?;
        }
        let why = if dead.is_empty() { "everything it held is done, failed or declined".to_owned() } else { format!("everything it held is over; {} dead and declined", dead.len()) };
        let row = map_of([
            ("kind", Value::String("ended".into())),
            ("by", Value::String("fleetd".into())),
            ("why", Value::String(why)),
            ("dead", Value::from(dead)),
        ]);
        close(home, &sid, "ended", row)?;
        ended.push(sid);
    }
    Ok(ended)
}

enum Piece {
    Over,
    Open,
    Dead,
}

/// Where one piece of work stands. A record of the resident jobs (it has a `status`) is over when its cure is no longer
/// due; one of this store's own when its state is terminal. One that does not read is open: what it is cannot be known.
fn piece(home: &Home<'_>, jobs: &FireHome, tid: &str) -> Piece {
    let Ok(rec) = home.load(tid) else { return Piece::Open };
    let text = |key: &str| rec.get(key).and_then(Value::as_str);
    let old = crate::fire_store::stamp(home.now() - OWED_S as f64);
    let (over, dead) = if text("status").is_some() {
        if jobs.log_ledger(tid).verify_and_read().is_err() {
            return Piece::Open;
        }
        let over = matches!(text("status"), Some("completed" | "superseded")) || !crate::resident::cure_due(jobs, tid);
        (over, rec.get("updated_ts").and_then(Value::as_f64).is_some_and(|at| at < home.now() - OWED_S as f64))
    } else {
        (text("state").is_some_and(|s| TERMINAL.contains(&s)), text("updated").is_some_and(|at| at < old.as_str()))
    };
    match (over, dead) {
        (true, _) => Piece::Over,
        (_, true) => Piece::Dead,
        _ => Piece::Open,
    }
}

/// Give up a dead piece of work, by a row in its own log and, in this store's form, its record's state.
fn decline(home: &Home<'_>, jobs: &FireHome, tid: &str, sid: &str) -> Result<(), String> {
    let mut rec = home.load(tid)?;
    let why = "no loop takes work this old; given up as the stop over it ended";
    if rec.contains_key("status") {
        let at = home.now() as u64;
        return jobs.record_event(tid, "declined", serde_json::json!({"stop": sid, "why": why}), at).map(|_| ()).map_err(|(_, e)| e);
    }
    home.log(tid, "declined", &map_of([("stop", Value::String(sid.to_owned())), ("why", Value::String(why.into()))]))?;
    rec.insert("state".into(), Value::String("declined".into()));
    home.save(&mut rec)
}

/// Tell one held trajectory's log, when it can still take a step and its log is in this store's form (module doc).
fn note(home: &Home<'_>, tid: &str, kind: &str, data: &Map<String, Value>) {
    let sealed_here = home.log_path(tid).is_ok_and(|log| chain::chain_path(&log).is_file());
    let ended = || {
        home.load(tid).is_ok_and(|rec| {
            rec.get("state").and_then(Value::as_str).is_some_and(|state| TERMINAL.contains(&state))
        })
    };
    if sealed_here && !ended() {
        let _ = home.log(tid, kind, data);
    }
}

fn targets(home: &Home<'_>, scope: &str, target: &str) -> Vec<String> {
    match scope {
        "one" => vec![target.to_owned()],
        "tree" => home.subtree(target),
        _ => home.ids(),
    }
}

fn stop_id_stamp(stamp: &str) -> String {
    stamp.chars().filter(|c| *c != ':' && *c != '-').take(15).collect()
}
