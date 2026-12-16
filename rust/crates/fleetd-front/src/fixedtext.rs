//! `fleet fixedtext [--json]` (duty 1): the fixed text each checkout loads before a seat's first turn, with the seats that
//! share it. gen3 `fleetd/seats/ops.py` `tops["fixedtext"]` over `fleetd/fixedtext.py`, ported from gen3's Rust arm
//! (fleet-rebuild a760f49072 rust/crates/fleetd-bin/src/cli_fixedtext.rs, task/13229) onto gen5's seams: the caller's
//! environment is the front's same-uid peer read (`CALLER_ENV`, handed as the request's `env`), the roster is duty 9's
//! checked read (`fleetd_chat::roster::roster_checked`), a seat's label is `fleetd_chat::names::seat_label`.
//!
//! Per checkout (a rostered seat's `cwd`): the instruction files of the harnesses its seats run (claude: the config home's
//! CLAUDE.md and fleet's seat guide beside it, every ancestor's CLAUDE.md, .claude/CLAUDE.md and CLAUDE.local.md, and the project memory index; codex: the
//! codex home's AGENTS.md and every ancestor's AGENTS.md), each once by its real path, sized; an unreadable file is named
//! and makes the row PARTIAL; a file only a harness no seat here runs would load is listed NOT COUNTED. Rows go largest
//! first. A caller whose environment the front cannot read is UNKNOWN (exit 1), never a survey of fleetd's own homes; a
//! roster that does not read is UNREADABLE (exit 1). Read-only: it caps and prunes nothing.

use fleetd_infra::argv::guard_tail;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{dumps_indented, PyJson};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// The caller environment the survey reads: the config and codex homes, and the home they default under.
pub const CALLER_ENV: [&str; 3] = ["HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];

const DEFAULT_HARNESS: &str = "claude";

pub const USAGE: &str = "usage: fleet fixedtext [--json]\n  The instruction files and project memory index each checkout loads before a seat's first turn, with the seats that share it. Read-only: it caps and prunes nothing.";

const UNREADABLE: &str = "fleet fixedtext: UNREADABLE — the roster could not be read, so no checkout can be attributed to its seats";

/// `fleet fixedtext ...`: `args` the words after the verb, `env` the caller's environment as the front read it (None: the
/// front could not read it), the roster under `chat_dir` (the chat store's, beside `global`).
pub fn serve(chat_dir: &Path, global: &Path, env: Option<&BTreeMap<String, String>>, args: &[String]) -> CliAnswer {
    let Some(env) = env else {
        if fleetd_infra::argv::asks_help(args) {
            return CliAnswer::out(0, USAGE.split('\n').map(String::from).collect());
        }
        return CliAnswer::refuse(1, "fleet fixedtext: UNKNOWN — the caller's environment could not be read here, so its config and codex dirs (CLAUDE_CONFIG_DIR, CODEX_HOME, HOME) are unknown".into());
    };
    if let Some((rc, said)) = guard_tail("fleet fixedtext", args, &["--json"], &[], USAGE) {
        let said: Vec<String> = said.split('\n').map(String::from).collect();
        return if rc == 0 { CliAnswer::out(0, said) } else { CliAnswer { lines: Vec::new(), notes: said, rc } };
    }
    let store = fleetd_chat::ChatStore::new(chat_dir.to_path_buf(), global.to_path_buf());
    let (rows, failed) = fleetd_chat::roster::roster_checked(&store);
    if failed {
        return CliAnswer::refuse(1, UNREADABLE.into());
    }
    let found = survey(&rows, env);
    let lines = if args.iter().any(|a| a == "--json") { render_json(&found) } else { render_text(&found) };
    CliAnswer::out(0, lines)
}

/// One checkout's fixed text.
struct Row {
    checkout: String,
    seats: Vec<String>,
    files: Vec<(String, u64)>,
    unreadable: Vec<String>,
    total: u64,
    unloaded: Vec<(String, u64)>,
}

/// `os.path.abspath`: lexical, against the front's working directory for a relative path.
fn abspath(raw: &str) -> String {
    let base = if raw.starts_with('/') { PathBuf::from(raw) } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(raw) };
    let mut parts: Vec<String> = Vec::new();
    for comp in base.components() {
        match comp {
            Component::RootDir => parts.clear(),
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    format!("/{}", parts.join("/"))
}

/// `os.path.realpath` for a path whose leaf may not exist: the deepest existing ancestor resolved, the rest joined.
fn realpath(raw: &str) -> String {
    let abs = abspath(raw);
    let mut cur = PathBuf::from(&abs);
    let mut tail: Vec<String> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut joined = real;
            for part in tail.iter().rev() {
                joined.push(part);
            }
            return joined.to_string_lossy().into_owned();
        }
        let Some(name) = cur.file_name().map(|n| n.to_string_lossy().into_owned()) else { return abs };
        tail.push(name);
        if !cur.pop() {
            return abs;
        }
    }
}

fn home_dir(env: &BTreeMap<String, String>) -> String {
    env.get("HOME").filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| "~".into())
}

fn config_dir(env: &BTreeMap<String, String>) -> String {
    env.get("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| format!("{}/.claude", home_dir(env).trim_end_matches('/')))
}

fn codex_dir(env: &BTreeMap<String, String>) -> String {
    env.get("CODEX_HOME").filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| format!("{}/.codex", home_dir(env).trim_end_matches('/')))
}

/// Claude Code's project slug: every character that is not ASCII alphanumeric becomes `-`.
pub fn slug(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// `os.path.join(a, b)`.
fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        b.to_owned()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Each path once, by its real path, first spelling kept.
fn once(paths: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    paths.into_iter().filter(|p| seen.insert(realpath(p))).collect()
}

/// The files `harness` loads for a seat in `cwd`, in load order.
fn candidates(cwd: &str, harness: &str, env: &BTreeMap<String, String>) -> Vec<String> {
    let cwd = abspath(cwd);
    let (mut paths, names): (Vec<String>, &[&str]) = if harness == "codex" {
        (vec![join(&codex_dir(env), "AGENTS.md")], &["AGENTS.md"])
    } else {
        (["CLAUDE.md", fleetd_seats::guide::CLAUDE_GUIDE].map(|rel| join(&config_dir(env), rel)).to_vec(), &["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"])
    };
    let parts: Vec<&str> = cwd.split('/').collect();
    for depth in 1..=parts.len() {
        let joined = parts[..depth].join("/");
        let at = if joined.is_empty() { "/" } else { joined.as_str() };
        paths.extend(names.iter().map(|name| join(at, name)));
    }
    if harness != "codex" {
        paths.push(join(&join(&join(&config_dir(env), "projects"), &slug(&cwd)), "memory/MEMORY.md"));
    }
    once(paths)
}

/// The paths that are there, sized; the ones that are there but do not stat, named.
fn sized(paths: Vec<String>) -> (Vec<(String, u64)>, Vec<String>) {
    let (mut files, mut unreadable) = (Vec::new(), Vec::new());
    for p in paths {
        match std::fs::metadata(&p) {
            Ok(meta) => files.push((p, meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => unreadable.push(p),
        }
    }
    (files, unreadable)
}

fn harness_of(row: Option<&Value>) -> &'static str {
    match row.and_then(|r| r.get("runtime")).and_then(|r| r.get("agent_harness")).and_then(Value::as_str) {
        Some("codex") => "codex",
        Some("claude") => "claude",
        _ => DEFAULT_HARNESS,
    }
}

fn survey(rows: &Map<String, Value>, env: &BTreeMap<String, String>) -> Vec<Row> {
    let mut by_checkout: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (seat, row) in rows {
        if let Some(cwd) = row.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty() && !c.chars().any(char::is_control)) {
            by_checkout.entry(abspath(cwd)).or_default().push(seat.clone());
        }
    }
    let mut found: Vec<Row> = by_checkout
        .into_iter()
        .map(|(cwd, seats)| {
            let present: BTreeSet<&str> = seats.iter().map(|s| harness_of(rows.get(s))).collect();
            let (here, away): (Vec<&str>, Vec<&str>) = ["claude", "codex"].into_iter().partition(|h| present.contains(h));
            let (files, unreadable) = sized(once(here.iter().flat_map(|h| candidates(&cwd, h, env)).collect()));
            let loaded: BTreeSet<String> = files.iter().map(|(p, _)| realpath(p)).collect();
            let (unloaded, _) = sized(once(away.iter().flat_map(|h| candidates(&cwd, h, env)).collect()));
            let unloaded = unloaded.into_iter().filter(|(p, _)| !loaded.contains(&realpath(p))).collect();
            let total = files.iter().map(|(_, n)| n).sum();
            Row { checkout: cwd, seats, files, unreadable, total, unloaded }
        })
        .collect();
    found.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.checkout.cmp(&b.checkout)));
    found
}

fn kb(size: u64) -> String {
    format!("{:.1} KB", size as f64 / 1024.0)
}

fn render_text(found: &[Row]) -> Vec<String> {
    if found.is_empty() {
        return vec!["no rostered seat has a recorded home".into()];
    }
    let mut lines = Vec::new();
    for row in found {
        let partial = if row.unreadable.is_empty() { String::new() } else { format!(" (PARTIAL: {} file(s) unreadable)", row.unreadable.len()) };
        let labels: Vec<String> = row.seats.iter().map(|s| fleetd_chat::names::seat_label(s)).collect();
        lines.push(format!("{} loads {} of fixed text before its first turn{partial}, shared by {}", row.checkout, kb(row.total), labels.join(", ")));
        lines.extend(row.files.iter().map(|(path, size)| format!("    {:>9}  {path}", kb(*size))));
        lines.extend(row.unreadable.iter().map(|path| format!("   UNREADABLE  {path}")));
        lines.extend(row.unloaded.iter().map(|(path, size)| format!("    {:>9}  {path}  (NOT COUNTED: no seat here runs the harness that loads it)", kb(*size))));
    }
    lines
}

/// gen3's `json.dumps(rows, indent=2)`, each row's keys in gen3's order.
fn render_json(found: &[Row]) -> Vec<String> {
    let sized = |xs: &[(String, u64)]| PyJson::Array(xs.iter().map(|(p, n)| PyJson::Array(vec![PyJson::str(p), PyJson::Int(n.to_string())])).collect());
    let rows = PyJson::Array(
        found
            .iter()
            .map(|r| {
                PyJson::obj([
                    ("files", sized(&r.files)),
                    ("unreadable", PyJson::Array(r.unreadable.iter().map(|p| PyJson::str(p)).collect())),
                    ("total", PyJson::Int(r.total.to_string())),
                    ("unloaded", sized(&r.unloaded)),
                    ("checkout", PyJson::str(&r.checkout)),
                    ("seats", PyJson::Array(r.seats.iter().map(|s| PyJson::str(&fleetd_chat::names::seat_label(s))).collect())),
                ])
            })
            .collect(),
    );
    dumps_indented(&rows, 2).split('\n').map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_kb_and_abspath_match_python() {
        assert_eq!(slug("/srv/demo/dev"), "-srv-demo-dev");
        assert_eq!(kb(1024), "1.0 KB");
        assert_eq!(kb(0), "0.0 KB");
        assert_eq!(abspath("/a/./b/../c"), "/a/c");
        assert_eq!(abspath("/"), "/");
    }
}
