//! `fab task mirror`: one pass that settles the follow records a harness task list filed (gen3 fleetd/taskmirror.py).
//!
//! It FILES NOTHING (gen 1's own ruling, fleet/452). What is left is the status leg, one way: every open record whose refs
//! name a harness item (`harness:<config home's basename>/<session>/<task id>`) is read against that item's own file, and
//! a record whose item finished (completed, deleted, cancelled, canceled, done) and which nobody touched since it was
//! filed (still `open`, still its first revision) is CLOSED through the record's normal close (`goals::close`), the
//! reason naming the source. A touched record stays open and is counted; pending, live, gone and unreadable items act on
//! nothing, and an unreadable file is REPORTED, never skipped. The harness lists are read-only inputs under each config
//! home `task_mirror.homes` names (glob patterns; `~` the user's home, `{fleet_home}` the fleet home), never the
//! process environment. `--apply` writes, at most `task_mirror.write_cap` closes a pass; the plain form decides and
//! writes nothing. Its timer was retired 12-02 (`--ensure-timer` says so).

use crate::argv::{take, Arity, Flag};
use crate::goals::{self, Stop};
use crate::record::{s, Record, Row};
use crate::settings::Settings;
use crate::verbs::said;
use crate::Tasks;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy;

const REF: &str = "harness:";
const ACTOR: &str = "task-mirror";
const TASKS: &str = "tasks";
const FINISHED: [&str; 5] = ["completed", "deleted", "cancelled", "canceled", "done"];
const LIVE: [&str; 3] = ["pending", "in_progress", "active"];
const USAGE: &str = "usage: fab task mirror [--apply] [--json] [--ensure-timer]\n       one settle pass of the harness task lists into this release's follow record; --apply writes it";
const FLAGS: [Flag; 4] = [
    Flag("--apply", "apply", Arity::Switch),
    Flag("--json", "json", Arity::Switch),
    Flag("--ensure-timer", "timer", Arity::Switch),
    Flag("--dry-run", "dry", Arity::Switch),
];

/// Whether a `cli.run` call writes: `task mirror` that is no help and no --dry-run (gen3 ops.py WRITES and writes()).
pub fn writes(words: &[String]) -> bool {
    words.len() >= 2 && words[0] == "task" && words[1] == "mirror" && !crate::argv::asks_help(words)
        && !words.iter().any(|w| w == "--dry-run")
}

/// The verb: `fab task mirror [--apply] [--json] [--ensure-timer]`, words after `task mirror`. A help ask answers the
/// usage (gen3 ops.py task_verb).
pub fn command(t: &Tasks, st: &Settings, args: &[String]) -> CliAnswer {
    if crate::argv::asks_help(args) {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let (fields, words) = match take(args, &FLAGS) {
        Ok(got) => got,
        Err(why) => return CliAnswer::refuse(2, format!("fab task mirror: {why}")),
    };
    if let Some(word) = words.first() {
        return CliAnswer::refuse(2, format!("fab task mirror: unexpected {word}\n{USAGE}"));
    }
    let on = |k: &str| fields.get(k).is_some_and(|v| v == &Value::Bool(true));
    if on("timer") {
        return CliAnswer::out(0, vec!["fab task mirror --ensure-timer: no timer runs this pass: fleet-task-mirror was retired 12-02, since nothing files a harness: ref for it to settle; `fab task mirror --apply` by hand is the pass".into()]);
    }
    let apply = on("apply") && !on("dry");
    let fleet_home = t.root().parent().unwrap_or(t.root()).to_path_buf();
    let report = match t.with_record(|r| {
        r.refresh()?;
        Ok(sweep(r, st, &fleet_home, apply))
    }) {
        Ok(report) => report,
        Err(why) => return CliAnswer::refuse(1, format!("fab task mirror: the native task record could not be read safely ({why})")),
    };
    let fin = &report["finished"];
    let empty = |k: &str| fin[k].as_array().is_none_or(Vec::is_empty);
    let unreadable = report["unreadable"].as_array().is_none_or(Vec::is_empty);
    if apply && empty("closed") && empty("kept") && empty("refused") && unreadable && !on("json") {
        // A pass with nothing to settle and nothing to say did nothing: the one answer every writing verb gives for that.
        return CliAnswer::out(0, vec![said("fab task mirror", "every mirrored source item is open, untouched or already settled")]);
    }
    let rc = if empty("refused") { 0 } else { 1 };
    if on("json") {
        return CliAnswer::out(rc, vec![fleetd_infra::pyjson::dumps_value(&report, None, true)]);
    }
    CliAnswer::out(rc, render(&report, apply))
}

/// gen3 sweep: count what the harness lists hold, then settle every mirrored record -> the report.
fn sweep(r: &mut Record, st: &Settings, fleet_home: &Path, apply: bool) -> Value {
    let (mut homes, mut sessions, mut seen, mut unreadable) = (0u64, 0u64, 0u64, Vec::new());
    let mut sources = BTreeMap::new();
    for home in config_homes(st, fleet_home) {
        let got = read_home(&home);
        homes += 1;
        sessions += got.sessions;
        seen += got.seen;
        unreadable.extend(got.bad.iter().map(|p| p.display().to_string()));
        sources.extend(got.sources);
    }
    let known: BTreeSet<String> = r.items(false).into_iter().flat_map(keys_of).collect();
    let already = sources.keys().filter(|k| known.contains(*k)).count();
    let unfiled = sources.keys().filter(|k| !known.contains(*k)).count();
    let finished = settle(r, &sources, apply, st.task_mirror_write_cap);
    json!({"homes": homes, "sessions": sessions, "seen": seen, "unreadable": unreadable, "already": already,
           "unfiled": unfiled, "finished": finished})
}

/// gen3 settle: close every open mirrored record whose source item finished -> its report. A key no walk saw is a
/// source that is gone: unknown is not done. The close is decided against the row the record holds under its lock.
fn settle(r: &mut Record, sources: &BTreeMap<String, String>, apply: bool, cap: u64) -> Value {
    let (mut closed, mut kept, mut refused) = (Vec::new(), Vec::new(), Vec::new());
    let (mut live, mut vanished, mut deferred, mut writes) = (0u64, 0u64, 0u64, 0u64);
    let mut records: Vec<Row> = r.items(false).into_iter().cloned().collect();
    records.sort_by(|a, b| s(a, "id").cmp(s(b, "id")));
    for record in records {
        let rid = s(&record, "id").to_owned();
        let keys = keys_of(&record);
        if keys.is_empty() {
            continue;
        }
        let statuses: Vec<Option<&str>> = keys.iter().map(|k| sources.get(k).map(String::as_str)).collect();
        if statuses.iter().all(Option::is_none) {
            vanished += 1;
            continue;
        }
        if !statuses.iter().flatten().any(|st| FINISHED.contains(st)) {
            if statuses.iter().flatten().any(|st| LIVE.contains(st)) {
                live += 1;
            }
            continue;
        }
        if !untouched(&record) {
            // A seat claimed, revised or acted on it: the row is theirs to close, and this pass says so by counting it.
            kept.push(json!({"id": rid, "why": "touched since it was filed"}));
            continue;
        }
        if !apply {
            closed.push(json!({"id": rid, "source": keys[0], "dry": true}));
            continue;
        }
        if writes >= cap {
            deferred += 1;
            continue;
        }
        writes += 1;
        let reason = format!("source item {}; closed by the task mirror", keys[0]);
        match goals::close(r, &rid, "done", &reason, ACTOR, false, false) {
            Ok(_) => closed.push(json!({"id": rid, "source": keys[0]})),
            Err(Stop::No(why) | Stop::Same(why)) => refused.push(json!({"id": rid, "why": why})),
            Err(Stop::Held { why, .. }) => refused.push(json!({"id": rid, "why": format!("held for its check: {why}")})),
        }
    }
    json!({"closed": closed, "kept": kept, "live": live, "vanished": vanished, "deferred": deferred, "refused": refused,
           "write_cap": cap})
}

/// gen3 render: the human report.
fn render(report: &Value, apply: bool) -> Vec<String> {
    let fin = &report["finished"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let rows = |k: &str| fin[k].as_array().cloned().unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or("?").to_owned();
    let mut lines = vec![format!(
        "fab task mirror: files no row (fleet/452); {} harness item(s) seen, {} already mirrored, {} not in the record, from {} session(s) in {} harness home(s)",
        n(&report["seen"]), n(&report["already"]), n(&report["unfiled"]), n(&report["sessions"]), n(&report["homes"])
    )];
    for path in report["unreadable"].as_array().into_iter().flatten() {
        lines.push(format!("  UNREADABLE {} — reported, never silently skipped", text(path)));
    }
    for row in rows("refused") {
        lines.push(format!("  refused {} — {}", text(&row["id"]), text(&row["why"])));
    }
    for row in rows("closed") {
        lines.push(format!("  {} {} ({})", if apply { "closed" } else { "would close" }, text(&row["id"]), text(&row["source"])));
    }
    for row in rows("kept") {
        lines.push(format!("  kept open {} — {}", text(&row["id"]), text(&row["why"])));
    }
    let deferred = n(&fin["deferred"]);
    lines.push(format!(
        "  {} live, {} vanished, {} kept open, {} closed{}",
        n(&fin["live"]),
        n(&fin["vanished"]),
        rows("kept").len(),
        if apply { rows("closed").len() } else { 0 },
        if deferred > 0 {
            format!(", {deferred} deferred to the next pass (at most {} writes per pass)", n(&fin["write_cap"]))
        } else {
            String::new()
        }
    ));
    if !apply {
        lines.push("  nothing was written — re-run with --apply".into());
    }
    lines
}

/// The harness keys a record carries in its refs, in order.
fn keys_of(record: &Row) -> Vec<String> {
    record.get("refs").and_then(Value::as_array).into_iter().flatten()
        .map(plain).filter(|r| r.starts_with(REF)).collect()
}

/// Nobody acted on the record since it was filed: still `open`, still its first revision.
fn untouched(record: &Row) -> bool {
    s(record, "state") == "open" && record.get("rev").and_then(Value::as_i64).filter(|r| *r != 0).unwrap_or(1) == 1
}

/// Python's str() of a JSON scalar, as the keys are spelled.
fn plain(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// gen3 config_homes: every config home whose `tasks/` tree this pass reads, each by real path once.
fn config_homes(st: &Settings, fleet_home: &Path) -> Vec<PathBuf> {
    let user = std::env::var_os("HOME").map(PathBuf::from);
    let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
    for pattern in &st.task_mirror_homes {
        let mut spelled = pattern.replace("{fleet_home}", &fleet_home.display().to_string());
        if let Some(home) = &user {
            if spelled == "~" || spelled.starts_with("~/") {
                spelled = format!("{}{}", home.display(), &spelled[1..]);
            }
        }
        for path in fleetd_seats::home::glob(&spelled) {
            let Ok(real) = std::fs::canonicalize(&path) else { continue };
            if seen.contains(&real) || !real.join(TASKS).is_dir() {
                continue;
            }
            seen.insert(real.clone());
            out.push(real);
        }
    }
    out
}

struct Home {
    sources: BTreeMap<String, String>,
    bad: Vec<PathBuf>,
    sessions: u64,
    seen: u64,
}

/// gen3 read_home: ({key: status}, unreadable paths, sessions, items seen) for one config home, id-sorted. A file that
/// does not parse is handed back, never skipped.
fn read_home(home: &Path) -> Home {
    let mut got = Home { sources: BTreeMap::new(), bad: Vec::new(), sessions: 0, seen: 0 };
    let root = home.join(TASKS);
    let label = home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for sid in sorted_names(&root) {
        let dir = root.join(&sid);
        if !dir.is_dir() {
            continue;
        }
        got.sessions += 1;
        for name in sorted_names(&dir) {
            if !name.ends_with(".json") || name.starts_with('.') {
                continue;
            }
            let path = dir.join(&name);
            let Some(Value::Object(item)) = read_item(&path) else {
                got.bad.push(path);
                continue;
            };
            got.seen += 1;
            let id = item.get("id").filter(|v| truthy(v)).map_or_else(|| name[..name.len() - 5].to_owned(), plain);
            let status = item.get("status").filter(|v| truthy(v)).map(plain).unwrap_or_default();
            got.sources.insert(format!("{REF}{label}/{sid}/{}", id.trim()), status.trim().to_lowercase());
        }
    }
    got
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    names
}

/// One harness item, read as gen3's pk.open_regular reads it: through its links to a regular file, never blocking on
/// anything else. None for a file that is not one, does not read, or is not JSON.
fn read_item(path: &Path) -> Option<Value> {
    const MAX_ITEM_BYTES: u64 = 4 << 20;
    let real = std::fs::canonicalize(path).ok()?;
    // fail-open-allow: gen3 taskmirror.py:126-129 catches (OSError, ValueError) and appends the path to bad; None here reaches read_home's `got.bad.push(path)`, so an unreadable item is named, never silently dropped
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&real, MAX_ITEM_BYTES, false).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn read_item_rejects_oversized_json_file() {
        let dir = std::env::temp_dir().join(format!("g5-w3-mirror-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.json");
        let doc = json!({"id": "big", "status": "a".repeat((4 << 20) + 64)});
        std::fs::write(&big, serde_json::to_vec(&doc).unwrap()).unwrap();
        let got = read_item(&big);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_none(), "oversized harness item must be refused");
    }
}
