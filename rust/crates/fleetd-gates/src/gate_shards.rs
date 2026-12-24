//! A declared gate's named shards and the receipts that stand for each one across trees: the gate's kept-verdict reuse.
//!
//! A SHARD STANDS on the newest receipt (by its `ts`, a red first on a tie) among the trees of the pushed head's recent
//! history (gate.shard_reuse_depth commits) that carries a verdict at this tree's key: green when every declared leg ran
//! and exited 0, and the run exited on its own (a normal exit; a signal or a stop is red) and either exited 0 or blamed
//! a declared leg; red otherwise. A whole run of the exact tree that went red or stopped with no leg record is every
//! shard's red. A receipt that ran only some shards (`only`, `fab gate`'s rerun of what is owed) is never a whole gate,
//! and a whole receipt whose own legs contradict its OK is no whole gate either. A land stands on its shards when every
//! declared shard stands green; one that does not refuses by name. gate.shard_reuse is off until another family agrees
//! this law.

use crate::gate_reuse;
use crate::land::git;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::glob::glob_matches;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// The receipt block's grammar version.
pub const BLOCK_VERSION: i64 = 2;
/// The receipt row's field and the spec's key for a run of named shards.
pub const FIELD: &str = "shards";
/// What the gate command reads to run only some legs: the owed shards' declared leg names, space-separated. A command
/// that ignores it runs every leg, and every leg it ran is recorded.
pub const LEGS_ENV: &str = "FAB_GATE_LEGS";
/// The declaration file every shard's inputs include.
const DECLARED: &str = "gate.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedShard {
    pub name: String,
    pub legs: Vec<String>,
    pub reads: Vec<String>,
    pub live: bool,
}

impl NamedShard {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "legs": self.legs, "reads": self.reads, "live": self.live})
    }
}

/// The declaration's shards as JSON, the form a spec carries and a key binds.
pub fn declaration_json(shards: &[NamedShard]) -> Value {
    Value::Array(shards.iter().map(NamedShard::to_json).collect())
}

fn word(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(c))
}

fn texts(v: Option<&Value>, what: &str, name: &str) -> Result<Vec<String>, String> {
    let words = v.and_then(Value::as_array).filter(|a| !a.is_empty()).ok_or_else(|| format!("shard {name}'s {what} is not a nonempty list"))?;
    words
        .iter()
        .map(|w| {
            w.as_str()
                .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()))
                .map(str::to_owned)
                .ok_or_else(|| format!("shard {name}'s {what} holds {w}, which is not a nonempty printable string"))
        })
        .collect()
}

fn read_ok(p: &str) -> bool {
    !p.starts_with('/') && !p.contains('\\') && p.split('/').all(|c| !matches!(c, "" | "." | ".." | ".git") && (!c.contains("**") || c == "**"))
}

/// The list form of a declaration's `shards`, read; `Err` is the refusal's words. The legs are exact leg-manifest names,
/// each in one shard: the declaration is the authoritative leg set a receipt is judged against.
pub fn parse(declared: &Value) -> Result<Vec<NamedShard>, String> {
    let items = declared.as_array().filter(|a| !a.is_empty()).ok_or("its shards list is empty")?;
    let mut out: Vec<NamedShard> = Vec::new();
    for item in items {
        let obj = item.as_object().ok_or_else(|| format!("shard {item} is not an object"))?;
        let name = obj.get("name").and_then(Value::as_str).filter(|n| word(n)).ok_or_else(|| {
            format!("shard {item} has no name that is a leg-manifest word ([A-Za-z0-9][A-Za-z0-9_.-]*)")
        })?;
        if let Some(extra) = obj.keys().find(|k| !matches!(k.as_str(), "name" | "legs" | "reads" | "live")) {
            return Err(format!("shard {name} has {extra:?}; a shard is name, legs, reads and optionally live"));
        }
        if out.iter().any(|s| s.name == name) {
            return Err(format!("shard {name} is declared twice"));
        }
        let legs = texts(obj.get("legs"), "legs", name)?;
        if let Some(bad) = legs.iter().find(|l| !word(l)) {
            return Err(format!("shard {name}'s leg {bad:?} is not a leg-manifest name (an exact name, never a pattern)"));
        }
        if let Some(dup) = legs.iter().find(|l| out.iter().any(|s| s.legs.contains(l)) || legs.iter().filter(|m| m == l).count() > 1) {
            return Err(format!("leg {dup} is declared in more than one place; each leg is in exactly one shard"));
        }
        let reads = texts(obj.get("reads"), "reads", name)?;
        if let Some(bad) = reads.iter().find(|r| !read_ok(r)) {
            return Err(format!("shard {name}'s read {bad:?} is not a normalized repository-relative path (and ** a whole component)"));
        }
        let live = match obj.get("live") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => return Err(format!("shard {name}'s live is {other}, not true or false")),
        };
        out.push(NamedShard { name: name.to_owned(), legs, reads, live });
    }
    Ok(out)
}

/// The shard a leg is declared in.
pub fn shard_of<'a>(leg: &str, shards: &'a [NamedShard]) -> Option<&'a NamedShard> {
    shards.iter().find(|s| s.legs.iter().any(|l| l == leg))
}

/// The owed shards' declared legs, the value of [`LEGS_ENV`].
pub fn legs_env(shards: &[NamedShard], only: &[String]) -> String {
    shards.iter().filter(|s| only.contains(&s.name)).flat_map(|s| s.legs.iter()).cloned().collect::<Vec<_>>().join(" ")
}

/// One tracked entry of a tree: (path, mode, object id).
pub type Entry = (String, String, String);

/// Every tracked entry of `rev`'s tree, read through the pinned git policy.
pub fn ls_tree(root: &Path, rev: &str, bound: Duration) -> Result<Vec<Entry>, String> {
    let (rc, out, err) = git::run_bytes(root, &["ls-tree", "-r", "-z", "--full-tree", rev], bound, &gate_reuse::PINNED_GIT, None);
    if rc != 0 {
        return Err(format!("git ls-tree {} failed: {}", git::short(rev), err.trim()));
    }
    let mut entries = Vec::new();
    for row in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(row);
        let (meta, path) = text.split_once('\t').ok_or("git ls-tree wrote a row with no tab")?;
        let mut m = meta.split(' ');
        let (Some(mode), Some(_kind), Some(oid)) = (m.next(), m.next(), m.next()) else {
            return Err(format!("git ls-tree wrote an unreadable row {meta:?}"));
        };
        entries.push((path.to_owned(), mode.to_owned(), oid.to_owned()));
    }
    entries.sort();
    Ok(entries)
}

fn selects(path: &str, pattern: &str) -> bool {
    path == pattern
        || path.strip_prefix(pattern).is_some_and(|rest| rest.starts_with('/'))
        || (pattern.contains(['*', '?', '[']) && glob_matches(path, pattern))
}

/// The command a key binds: this minter, the declared suite command and the pinned argv.
pub fn runner(suite_command: &Value, argv: &[String]) -> Value {
    json!({"minter": crate::gate_mint::MINTER, "suite_command": suite_command, "argv": argv})
}

pub fn is_runtime(v: &Value) -> bool {
    v.as_object().is_some_and(|o| {
        o.len() == 3
            && ["runner", "toolchain", "sandbox"].iter().all(|k| o.get(*k).and_then(Value::as_str).is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())))
    })
}

/// Normalize a repo-relative path word from `argv` (e.g. `./gate.sh`, `./scripts//gate.sh`, `a/b/../gate.sh`)
/// into `git ls-tree`'s canonical form. Returns `None` for empty words, absolute paths, backslashes, or paths
/// that escape the repository root.
fn normalize_rel_path(word: &str) -> Option<String> {
    if word.is_empty() || word.starts_with('/') || word.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in word.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

enum ArgvInputs {
    Paths(BTreeSet<String>),
    /// Inline shell/interpreter command (e.g. `sh -c`, `bash -lc`, `python3 -c`, `node -e`, `env -S`) whose executed
    /// script paths cannot be extracted safely from bare argv words: bind every tracked entry so no script edit can
    /// reuse a pre-edit shard green.
    WholeTree,
}

fn cmd_basename(arg: &str) -> &str {
    arg.rsplit('/').next().unwrap_or(arg)
}

fn is_shell_cmd(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "dash" | "ash" | "ksh" | "mksh" | "zsh" | "fish" | "csh" | "tcsh")
}

fn is_python_cmd(name: &str) -> bool {
    name == "python"
        || name == "python2"
        || name == "python3"
        || name.starts_with("python3.")
        || name == "pypy"
        || name == "pypy3"
}

fn is_node_like_cmd(name: &str) -> bool {
    matches!(name, "node" | "nodejs" | "bun")
}

fn is_perl_or_ruby_cmd(name: &str) -> bool {
    matches!(name, "perl" | "ruby")
}

fn is_inline_command(argv: &[&str]) -> bool {
    let mut i = 0;
    while i < argv.len() {
        let cmd = cmd_basename(argv[i]);
        if cmd == "env" {
            i += 1;
            while i < argv.len() {
                let arg = argv[i];
                if arg == "--" {
                    i += 1;
                    break;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    if arg == "-S"
                        || arg == "--split-string"
                        || arg.starts_with("--split-string=")
                        || (!arg.starts_with("--") && arg[1..].contains('S'))
                        || arg == "-C"
                        || arg == "--chdir"
                        || arg.starts_with("--chdir=")
                        || (!arg.starts_with("--") && arg[1..].contains('C'))
                    {
                        return true;
                    }
                    if matches!(arg, "-u" | "--unset" | "-a" | "--argv0") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg.contains('=') {
                    i += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        let args = &argv[i + 1..];
        if is_shell_cmd(cmd) {
            let mut j = 0;
            while j < args.len() {
                let arg = args[j];
                if arg == "--" || arg == "-" {
                    return false;
                }
                if arg == "-c" || arg == "--command" || arg.starts_with("--command=") {
                    return true;
                }
                if arg == "-o" || arg == "+o" {
                    j += 2;
                    continue;
                }
                if let Some(rest) = arg.strip_prefix("--") {
                    if matches!(rest, "rcfile" | "init-file") {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if let Some(short) = arg.strip_prefix('-') {
                    if short.contains('c') {
                        return true;
                    }
                    if short.ends_with('o') {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if let Some(short) = arg.strip_prefix('+') {
                    if short.ends_with('o') {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                return false;
            }
            return false;
        }
        if is_python_cmd(cmd) {
            let mut j = 0;
            while j < args.len() {
                let arg = args[j];
                if arg == "--" || arg == "-" {
                    return false;
                }
                if arg == "-c" || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c')) {
                    return true;
                }
                if matches!(arg, "-W" | "-X" | "--check-hash-based-pycs") {
                    j += 2;
                    continue;
                }
                if arg.starts_with('-') {
                    j += 1;
                    continue;
                }
                return false;
            }
            return false;
        }
        if is_node_like_cmd(cmd) {
            let mut j = 0;
            while j < args.len() {
                let arg = args[j];
                if arg == "--" || arg == "-" {
                    return false;
                }
                if matches!(arg, "-e" | "--eval" | "-p" | "--print")
                    || arg.starts_with("--eval=")
                    || arg.starts_with("--print=")
                    || (arg.starts_with('-') && !arg.starts_with("--") && (arg[1..].contains('e') || arg[1..].contains('p')))
                {
                    return true;
                }
                if matches!(arg, "-r" | "--require" | "--import" | "-C" | "--conditions" | "--loader") {
                    j += 2;
                    continue;
                }
                if arg.starts_with('-') {
                    j += 1;
                    continue;
                }
                return false;
            }
            return false;
        }
        if cmd == "deno" {
            return args.first().copied() == Some("eval");
        }
        if is_perl_or_ruby_cmd(cmd) {
            let mut j = 0;
            while j < args.len() {
                let arg = args[j];
                if arg == "--" || arg == "-" {
                    return false;
                }
                if arg == "-e"
                    || arg == "-E"
                    || (arg.starts_with('-') && !arg.starts_with("--") && (arg[1..].contains('e') || arg[1..].contains('E')))
                {
                    return true;
                }
                if arg.starts_with('-') {
                    j += 1;
                    continue;
                }
                return false;
            }
            return false;
        }
        return false;
    }
    false
}

fn argv_paths(runner: &Value) -> ArgvInputs {
    let words: Vec<&str> = runner
        .get("argv")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if is_inline_command(&words) {
        return ArgvInputs::WholeTree;
    }
    ArgvInputs::Paths(words.into_iter().filter_map(normalize_rel_path).collect())
}

fn shard_inputs(entries: &[Entry], shard: &NamedShard, argv: &ArgvInputs) -> Vec<Value> {
    entries
        .iter()
        .filter(|(path, _, _)| match argv {
            ArgvInputs::WholeTree => true,
            ArgvInputs::Paths(paths) => {
                path == DECLARED || paths.contains(path.as_str()) || shard.reads.iter().any(|r| selects(path, r))
            }
        })
        .map(|(path, mode, oid)| json!([path, mode, oid]))
        .collect()
}

/// Each shard's key at a tree whose entries are `entries`, run by `runner` under the runtime identity `runtime`.
pub fn keys(entries: &[Entry], shards: &[NamedShard], runner: &Value, runtime: &Value) -> BTreeMap<String, String> {
    let argv = argv_paths(runner);
    let declaration = declaration_json(shards);
    shards
        .iter()
        .map(|shard| {
            let inputs = shard_inputs(entries, shard, &argv);
            let body = json!({"v": BLOCK_VERSION, "name": shard.name, "declaration": declaration, "runner": runner, "runtime": runtime, "inputs": inputs});
            (shard.name.clone(), sha256_hex(pyjson::dumps(&PyJson::from(&body)).as_bytes()))
        })
        .collect()
}

/// A leg's exit as the receipt records it: its code, or null for one that never finished or whose row did not read.
pub type LegExit = (String, Option<i64>);

/// The receipt's `shards` block: the declared legs of each shard in the order they ran, plus undeclared legs, even
/// when there is no runtime or key. `unread` names why a requested key could not be computed.
pub fn block(shards: &[NamedShard], legs: &[LegExit], only: Option<&[String]>, keyed: Option<(&Value, &BTreeMap<String, String>)>, unread: Option<&str>) -> PyJson {
    let entries: Vec<Value> = shards
        .iter()
        .map(|s| {
            let mine: Vec<Value> = legs.iter().filter(|(leg, _)| s.legs.contains(leg)).map(|(leg, rc)| json!([leg, rc])).collect();
            json!({"name": s.name, "key": keyed.and_then(|(_, keys)| keys.get(&s.name)), "legs": mine})
        })
        .collect();
    let undeclared: Vec<Value> = legs.iter().filter(|(leg, _)| shard_of(leg, shards).is_none()).map(|(leg, rc)| json!([leg, rc])).collect();
    let runtime = keyed.map(|(runtime, _)| runtime);
    PyJson::from(&json!({"v": BLOCK_VERSION, "only": only, "runtime": runtime, "entries": entries, "undeclared": undeclared, "unread": unread}))
}

/// What a receipt's block names as run only (`None` for a whole run, or a row with no block).
pub fn only_of(row: &Value) -> Option<Vec<String>> {
    row.get(FIELD)?.get("only")?.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

fn rc_of(row: &Value) -> Option<i64> {
    match row.get("rc") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

fn recorded(block: &Value) -> Vec<(String, Option<i64>)> {
    let mut out = Vec::new();
    for e in block.get("entries").and_then(Value::as_array).into_iter().flatten() {
        for leg in e.get("legs").and_then(Value::as_array).into_iter().flatten() {
            let name = leg.get(0).and_then(Value::as_str).unwrap_or("?").to_owned();
            out.push((name, leg.get(1).and_then(Value::as_i64)));
        }
    }
    out
}

/// Verify every recorded entry for `leg` in `got`: the leg must have run at least once, and every occurrence must
/// have exited 0 (a failing or unfinished second manifest entry never hides behind an earlier 0).
fn check_leg(got: &[(String, Option<i64>)], leg: &str, absent: &str) -> Result<(), String> {
    let mut ran = false;
    for (n, rc) in got {
        if n != leg {
            continue;
        }
        ran = true;
        match rc {
            Some(0) => {}
            Some(c) => return Err(format!("its leg {leg} exited {c}")),
            None => return Err(format!("its leg {leg} did not finish")),
        }
    }
    if ran { Ok(()) } else { Err(absent.to_owned()) }
}

/// Why a whole receipt that says OK is contradicted by its own named-leg results, if it is: a declared leg that exited
/// non-zero, never finished or never ran, or a leg no shard declares. `None` for a row with no block of ours.
pub fn contradiction(row: &Value, shards: &[NamedShard]) -> Option<String> {
    let block = row.get(FIELD).filter(|b| b.get("v").and_then(Value::as_i64) == Some(BLOCK_VERSION))?;
    if let Some(leg) = block.get("undeclared").and_then(Value::as_array).and_then(|u| u.first()) {
        return Some(format!("it recorded leg {}, which no declared shard names", leg.get(0).and_then(Value::as_str).unwrap_or("?")));
    }
    let got = recorded(block);
    for leg in shards.iter().flat_map(|s| s.legs.iter()) {
        if let Err(why) = check_leg(&got, leg, &format!("its declared leg {leg} never ran")) {
            return Some(why);
        }
    }
    None
}

/// One shard's standing at a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The newest receipt with a verdict at its key is green: that receipt's id.
    Green(String),
    /// The newest is red: that receipt's id and why.
    Red(String, String),
    /// No receipt carries a verdict at its key.
    Owed,
}

/// Whether a receipt's green legs may read green (`Err` says why not): only when its command exited on its own with a
/// normal status (an integer rc of 0 or more, not UNKNOWN: a signal, a stop or a moved run proves nothing of what it never
/// finished), it recorded no leg the declaration does not name, and it either exited 0 or blamed a declared leg of its
/// own. A command red outside its legs lends no shard a green.
fn row_trust(row: &Value, block: &Value) -> Result<(), String> {
    let Some(rc) = rc_of(row).filter(|_| row.get("status").and_then(Value::as_str) != Some("UNKNOWN")) else {
        return Err("its run did not exit on its own".into());
    };
    if rc < 0 {
        return Err(format!("its run was ended by signal {}", -rc));
    }
    if let Some(leg) = block.get("undeclared").and_then(Value::as_array).and_then(|u| u.first()) {
        return Err(format!("its run recorded leg {}, which no declared shard names", leg.get(0).and_then(Value::as_str).unwrap_or("?")));
    }
    if rc == 0 || recorded(block).iter().any(|(_, c)| *c != Some(0)) {
        Ok(())
    } else {
        Err(format!("its run exited {rc} with no red leg to blame"))
    }
}

/// Whether `row` is a receipt of this declared command: its id recomputes and it ran this suite command and argv.
fn of_command(row: &Value, suite_command: &Value, argv: &Value) -> bool {
    row.get("id").and_then(Value::as_str).is_some_and(|id| gate_reuse::receipt_id(row).as_deref() == Some(id))
        && row.get("suite_command") == Some(suite_command)
        && row.get("argv") == Some(argv)
}

/// Whether `row` ran on a clean, unmoved checkout with a valid commit head.
fn clean_unmoved(row: &Value) -> bool {
    row.get("dirty") == Some(&Value::Bool(false))
        && row.get("dirty_after") == Some(&Value::Bool(false))
        && row.get("head").and_then(Value::as_str).is_some_and(crate::gate::is_full_commit_sha)
        && row.get("head_after") == row.get("head")
        && row.get("tree_after") == row.get("tree")
}

/// Whether `row` may carry shard verdicts for this declared command: a suite receipt of it, on a clean unmoved checkout,
/// holding a keyed block of this grammar with a runtime identity. Anything else is no evidence of a shard.
pub fn is_evidence(row: &Value, suite_command: &Value, argv: &Value) -> bool {
    of_command(row, suite_command, argv)
        && row.get("suite") == Some(&Value::Bool(true))
        && clean_unmoved(row)
        && row.get(FIELD).is_some_and(|b| {
            b.get("v").and_then(Value::as_i64) == Some(BLOCK_VERSION)
                && b.get("runtime").is_some_and(is_runtime)
                && b.get("entries").and_then(Value::as_array).is_some_and(|e| !e.is_empty())
        })
}

/// The verdict a receipt carries for `shard` (its `entry`, or none): `None` when it carries none (a partial run that
/// was not asked this shard and recorded none of its legs), `Ok` green when every declared leg ran and exited 0 under
/// the row's `trust`, `Err` red with why. A leg the declaration names and the run did not record is red, never skipped.
fn verdict(shard: &NamedShard, entry: Option<&Value>, only: Option<&[String]>, trust: &Result<(), String>) -> Option<Result<(), String>> {
    let got: Vec<(String, Option<i64>)> = entry
        .and_then(|e| e.get("legs"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|l| (l.get(0).and_then(Value::as_str).unwrap_or("?").to_owned(), l.get(1).and_then(Value::as_i64)))
        .collect();
    let asked = only.is_none_or(|o| o.iter().any(|n| n == &shard.name));
    if !asked && got.is_empty() {
        return None;
    }
    for leg in &shard.legs {
        if let Err(why) = check_leg(&got, leg, &format!("its leg {leg} did not run")) {
            return Some(Err(why));
        }
    }
    Some(trust.clone())
}

/// The trees whose receipts may stand for `tree`: itself, then those of the `depth` newest commits reachable from `roots`.
pub fn candidate_trees(root: &Path, roots: &[&str], tree: &str, depth: i64, bound: Duration) -> Result<Vec<String>, String> {
    let mut trees = vec![tree.to_owned()];
    if depth > 0 && !roots.is_empty() {
        let max = format!("--max-count={depth}");
        let mut args = vec!["log", "--format=%T", max.as_str()];
        args.extend(roots.iter().copied());
        let ran = git::run(root, &args, bound, &gate_reuse::PINNED_GIT);
        if !ran.ok() {
            return Err(format!("the history of {} does not read: {}", roots.iter().map(|r| git::short(r)).collect::<Vec<_>>().join(" "), ran.said(200)));
        }
        for t in ran.out.lines().map(str::trim).filter(|t| git::is_oid(t)) {
            if !trees.iter().any(|k| k == t) {
                trees.push(t.to_owned());
            }
        }
    }
    Ok(trees)
}

/// What a land (or `fab gate`'s plan) asks of the shards: the declared command they must bind and where to look.
pub struct Ask<'a> {
    pub top: &'a Path,
    pub roots: &'a [&'a str],
    pub tree: &'a str,
    pub shards: &'a [NamedShard],
    pub suite_command: &'a Value,
    pub argv: &'a [String],
    pub fab_home: &'a Path,
    pub depth: i64,
    pub bound: Duration,
}

/// Each declared shard's standing at `ask.tree`. The runtime the shards are judged under is the newest evidence
/// receipt's (the one a rerun meets), so receipts of another runner, toolchain or sandbox key differently and stand for
/// nothing; a live shard stands only on a receipt of this exact tree; and a whole run of this exact tree that went red
/// or stopped with no leg record stands red for every shard (its verdict, never overruled by an older green). `Err` when
/// the tree, its history or the ledger does not read.
pub fn standings(ask: &Ask<'_>) -> Result<BTreeMap<String, Standing>, String> {
    let entries = ls_tree(ask.top, ask.tree, ask.bound)?;
    let argv = json!(ask.argv);
    let ledger = crate::gate_ledger::ledger_path(ask.fab_home);
    let mut rows: Vec<(String, Value)> = Vec::new();
    for tree in candidate_trees(ask.top, ask.roots, ask.tree, ask.depth, ask.bound)? {
        for row in crate::gate_ledger::rows_for_tree(&ledger, &tree, true).map_err(|why| format!("ledger unreadable: {why}"))? {
            rows.push((tree.clone(), row));
        }
    }
    let ts = |row: &Value| row.get("ts").and_then(Value::as_str).unwrap_or("").to_owned();
    // `rows` is exact-tree first and newest-append first within each tree, so strict `>` keeps the newest row on a
    // same-second tie rather than `max_by_key`'s last (oldest) row.
    let mut newest_rt: Option<(String, Value)> = None;
    for (_, r) in &rows {
        if !is_evidence(r, ask.suite_command, &argv) {
            continue;
        }
        let t = ts(r);
        if newest_rt.as_ref().is_none_or(|(best_t, _)| t > *best_t) {
            if let Some(rt) = r.get(FIELD).and_then(|b| b.get("runtime")).cloned() {
                newest_rt = Some((t, rt));
            }
        }
    }
    let runtime = newest_rt.map(|(_, rt)| rt);
    let want_runner = runner(ask.suite_command, ask.argv);
    let want_argv = argv_paths(&want_runner);
    let want_inputs: BTreeMap<&str, Vec<Value>> = ask.shards.iter().map(|s| (s.name.as_str(), shard_inputs(&entries, s, &want_argv))).collect();
    let want = runtime.as_ref().map(|rt| keys(&entries, ask.shards, &want_runner, rt));
    let mut tree_cache: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    // name -> (ts, red, receipt id, verdict): the newest verdict, a red first on a tie.
    let mut best: BTreeMap<String, (String, bool, String, Result<(), String>)> = BTreeMap::new();
    let mut offer = |name: &str, at: String, id: &str, got: Result<(), String>| {
        let red = got.is_err();
        if best.get(name).is_none_or(|(t, r, _, _)| (at.as_str(), red) > (t.as_str(), *r)) {
            best.insert(name.to_owned(), (at, red, id.to_owned(), got));
        }
    };
    for (tree, row) in &rows {
        let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
        let exact = tree == ask.tree;
        if !is_evidence(row, ask.suite_command, &argv) {
            if !of_command(row, ask.suite_command, &argv) {
                continue;
            }
            let only = only_of(row);
            let block = row.get(FIELD).filter(|b| b.get("v").and_then(Value::as_i64) == Some(BLOCK_VERSION));
            let contradicted = only.is_none().then(|| contradiction(row, ask.shards)).flatten();
            let green = rc_of(row) == Some(0) && row.get("status").and_then(Value::as_str) == Some("OK") && contradicted.is_none();
            if green && block.is_none() {
                continue;
            }
            let fallback_why = contradicted.unwrap_or_else(|| {
                let status = row.get("status").and_then(Value::as_str).unwrap_or("?");
                let rc = rc_of(row).map_or("None".into(), |c| c.to_string());
                if exact && only.is_none() {
                    format!("its whole run of this tree is {status} (rc {rc}) with no leg record")
                } else {
                    format!("its run of tree {tree} is {status} (rc {rc}) with no keyed leg record")
                }
            });
            if !exact && !tree_cache.contains_key(tree) {
                tree_cache.insert(tree.clone(), ls_tree(ask.top, tree, ask.bound)?);
            }
            let listed: Vec<&Value> = block.and_then(|b| b.get("entries")).and_then(Value::as_array).into_iter().flatten().collect();
            let trust = block.map(|b| row_trust(row, b));
            let clean = clean_unmoved(row);
            for shard in ask.shards {
                if !exact {
                    if shard.live {
                        continue;
                    }
                    let Some(anc_entries) = tree_cache.get(tree) else { continue };
                    if shard_inputs(anc_entries, shard, &want_argv) != want_inputs[shard.name.as_str()] {
                        continue;
                    }
                }
                if let (Some(_), Some(trust)) = (block, &trust) {
                    let entry = listed.iter().copied().find(|e| e.get("name").and_then(Value::as_str) == Some(shard.name.as_str()));
                    match verdict(shard, entry, only.as_deref(), trust) {
                        Some(Err(vwhy)) => offer(&shard.name, ts(row), id, Err(vwhy)),
                        Some(Ok(())) if !clean && !green => offer(&shard.name, ts(row), id, Err(fallback_why.clone())),
                        _ => {}
                    }
                } else if !green && only.as_deref().is_none_or(|o| o.iter().any(|n| n == &shard.name)) {
                    offer(&shard.name, ts(row), id, Err(fallback_why.clone()));
                }
            }
            continue;
        }
        let Some(want) = &want else { continue };
        let block = &row[FIELD];
        let only = only_of(row);
        let trust = row_trust(row, block);
        let listed: Vec<&Value> = block.get("entries").and_then(Value::as_array).into_iter().flatten().collect();
        for shard in ask.shards {
            if shard.live && !exact {
                continue;
            }
            let entry = listed.iter().copied().find(|e| e.get("name").and_then(Value::as_str) == Some(shard.name.as_str()));
            let key_matches = entry.and_then(|e| e.get("key")).and_then(Value::as_str) == want.get(&shard.name).map(String::as_str);
            if key_matches {
                if let Some(got) = verdict(shard, entry, only.as_deref(), &trust) {
                    offer(&shard.name, ts(row), id, got);
                }
            } else if let Some(Err(why)) = verdict(shard, entry, only.as_deref(), &trust) {
                // A key mismatch on a tree whose inputs for this shard are the asked tree's (the exact tree, or an
                // ancestor the change left untouched for it) means another runtime: a green under another runtime never
                // stands, but its red must not be dropped, here or one unrelated commit later.
                if !exact && !tree_cache.contains_key(tree) {
                    tree_cache.insert(tree.clone(), ls_tree(ask.top, tree, ask.bound)?);
                }
                let same_inputs = exact
                    || tree_cache.get(tree).is_some_and(|anc| shard_inputs(anc, shard, &want_argv) == want_inputs[shard.name.as_str()]);
                if same_inputs {
                    offer(&shard.name, ts(row), id, Err(why));
                }
            }
        }
    }
    Ok(ask
        .shards
        .iter()
        .map(|s| {
            let standing = match best.remove(&s.name) {
                None => Standing::Owed,
                Some((_, _, id, Ok(()))) => Standing::Green(id),
                Some((_, _, id, Err(why))) => Standing::Red(id, why),
            };
            (s.name.clone(), standing)
        })
        .collect())
}

/// The receipts a land stands on, one per declared shard in declaration order, or the one-line reason it does not.
pub fn qualify(ask: &Ask<'_>) -> Result<Vec<(String, String)>, String> {
    let standing = standings(ask)?;
    let mut held = Vec::new();
    let mut green = Vec::new();
    for shard in ask.shards {
        match standing.get(&shard.name) {
            Some(Standing::Green(id)) => green.push((shard.name.clone(), id.clone())),
            Some(Standing::Red(id, why)) => held.push(format!("shard {}: receipt {id} is red ({why})", shard.name)),
            _ if shard.live => held.push(format!("shard {}: it is live, and no receipt of tree {} ran it", shard.name, ask.tree)),
            _ => held.push(format!("shard {}: no receipt for its inputs at tree {}", shard.name, ask.tree)),
        }
    }
    if held.is_empty() {
        Ok(green)
    } else {
        Err(held.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl() -> Vec<NamedShard> {
        parse(&json!([
            {"name": "a", "legs": ["a-1", "a-2"], "reads": ["src/a"]},
            {"name": "b", "legs": ["b"], "reads": ["src/b/**/*.rs"]},
            {"name": "rest", "legs": ["c"], "reads": ["docs"], "live": true}
        ]))
        .unwrap()
    }

    fn entries(files: &[(&str, &str)]) -> Vec<Entry> {
        let mut e: Vec<Entry> = files.iter().map(|(p, o)| (p.to_string(), "100644".to_string(), o.to_string())).collect();
        e.sort();
        e
    }

    fn rt(x: &str) -> Value {
        json!({"runner": x.repeat(64), "toolchain": "b".repeat(64), "sandbox": "c".repeat(64)})
    }

    #[test]
    fn a_declaration_names_exact_legs_each_in_one_shard() {
        assert!(parse(&json!([{"name": "a", "legs": ["a-*"], "reads": ["x"]}])).unwrap_err().contains("never a pattern"));
        assert!(parse(&json!([{"name": "a", "legs": ["l"], "reads": ["x"]}, {"name": "b", "legs": ["l"], "reads": ["x"]}])).unwrap_err().contains("exactly one shard"));
        assert!(parse(&json!([{"name": "a", "legs": ["l"], "reads": ["../x"]}])).unwrap_err().contains("normalized"));
        assert!(parse(&json!([{"name": "a", "legs": ["l"], "reads": ["x"], "more": 1}])).unwrap_err().contains("optionally live"));
        assert!(parse(&json!([{"name": "a", "legs": ["l"], "reads": ["x"], "live": "yes"}])).unwrap_err().contains("live"));
        assert!(parse(&json!([])).is_err());
        let d = decl();
        assert!(d[2].live && !d[0].live);
        assert_eq!(shard_of("a-2", &d).unwrap().name, "a");
        assert!(shard_of("zzz", &d).is_none());
        assert_eq!(legs_env(&d, &["a".into(), "rest".into()]), "a-1 a-2 c");
    }

    #[test]
    fn a_shards_key_moves_with_its_own_inputs_the_gate_its_command_or_its_runtime() {
        let d = decl();
        let run = runner(&json!({"argv": ["sh", "gate.sh"]}), &["sh".into(), "gate.sh".into()]);
        let base = [("gate.json", "1"), ("gate.sh", "2"), ("src/a/x.rs", "3"), ("src/b/y/z.rs", "4"), ("src/b/n.txt", "5"), ("other", "6")];
        let k0 = keys(&entries(&base), &d, &run, &rt("a"));
        let mut b_changed = base;
        b_changed[3] = ("src/b/y/z.rs", "40");
        let k1 = keys(&entries(&b_changed), &d, &run, &rt("a"));
        assert_eq!(k0["a"], k1["a"]);
        assert_ne!(k0["b"], k1["b"]);
        let mut unread = base;
        unread[4] = ("src/b/n.txt", "50");
        unread[5] = ("other", "60");
        assert_eq!(k0, keys(&entries(&unread), &d, &run, &rt("a")));
        let mut script = base;
        script[1] = ("gate.sh", "20");
        let k2 = keys(&entries(&script), &d, &run, &rt("a"));
        assert!(d.iter().all(|s| k0[&s.name] != k2[&s.name]), "the gate's own script is every shard's input");
        let other = runner(&json!({"argv": ["sh", "other.sh"]}), &["sh".into(), "other.sh".into()]);
        assert!(d.iter().all(|s| k0[&s.name] != keys(&entries(&base), &d, &other, &rt("a"))[&s.name]), "another command");
        assert!(d.iter().all(|s| k0[&s.name] != keys(&entries(&base), &d, &run, &rt("d"))[&s.name]), "another runtime");
        assert!(is_runtime(&rt("a")) && !is_runtime(&json!({"runner": "x"})));
    }

    #[test]
    fn a_shard_is_green_only_when_every_declared_leg_ran_and_exited_0() {
        let d = decl();
        let a = &d[0];
        let t = Ok(());
        let e = |legs: Value| json!({"name": "a", "key": "k", "legs": legs});
        assert_eq!(verdict(a, Some(&e(json!([["a-1", 0], ["a-2", 0]]))), None, &t), Some(Ok(())));
        assert_eq!(verdict(a, Some(&e(json!([["a-1", 0]]))), None, &t), Some(Err("its leg a-2 did not run".into())));
        assert_eq!(verdict(a, Some(&e(json!([]))), None, &t), Some(Err("its leg a-1 did not run".into())), "a whole run that recorded none");
        assert_eq!(verdict(a, None, None, &t), Some(Err("its leg a-1 did not run".into())));
        assert!(verdict(a, Some(&e(json!([["a-1", 0], ["a-2", -9]]))), None, &t).unwrap().unwrap_err().contains("exited -9"));
        assert!(verdict(a, Some(&e(json!([["a-1", null], ["a-2", 0]]))), None, &t).unwrap().unwrap_err().contains("did not finish"));
        assert_eq!(verdict(a, Some(&e(json!([]))), Some(&["b".to_string()]), &t), None, "not asked, ran none");
        assert!(verdict(a, Some(&e(json!([]))), Some(&["a".to_string()]), &t).unwrap().is_err(), "asked, ran none");
        let distrust = Err("its run exited 1 with no red leg to blame".to_string());
        assert_eq!(verdict(a, Some(&e(json!([["a-1", 0], ["a-2", 0]]))), None, &distrust), Some(distrust.clone()));
    }

    #[test]
    fn a_run_red_outside_its_legs_stopped_or_signalled_lends_no_leg_a_green() {
        let block = |rc: Value| json!({"entries": [{"name": "a", "legs": [["a-1", rc]]}], "undeclared": []});
        assert_eq!(row_trust(&json!({"rc": 0, "status": "OK"}), &block(json!(0))), Ok(()));
        assert_eq!(row_trust(&json!({"rc": 1, "status": "FAILED"}), &block(json!(1))), Ok(()), "a red leg is to blame");
        assert!(row_trust(&json!({"rc": 1, "status": "FAILED"}), &block(json!(0))).unwrap_err().contains("no red leg to blame"));
        assert!(row_trust(&json!({"rc": null, "status": "UNKNOWN"}), &block(json!(0))).unwrap_err().contains("did not exit on its own"));
        assert!(row_trust(&json!({"rc": 0, "status": "UNKNOWN"}), &block(json!(0))).is_err(), "a moved or dirty run");
        assert!(row_trust(&json!({"rc": -15, "status": "FAILED"}), &block(json!(1))).unwrap_err().contains("signal 15"), "a signal is never normal, blamed or not");
        let extra = json!({"entries": [{"name": "a", "legs": [["a-1", 0]]}], "undeclared": [["x", 0]]});
        assert!(row_trust(&json!({"rc": 0, "status": "OK"}), &extra).unwrap_err().contains("no declared shard names"));
    }

    #[test]
    fn a_whole_ok_receipt_is_contradicted_by_its_own_legs() {
        let d = decl();
        let row = |legs: Value, undeclared: Value| json!({"shards": {"v": BLOCK_VERSION, "entries": [{"name": "a", "legs": legs}, {"name": "b", "legs": [["b", 0]]}, {"name": "rest", "legs": [["c", 0]]}], "undeclared": undeclared}});
        assert_eq!(contradiction(&row(json!([["a-1", 0], ["a-2", 0]]), json!([])), &d), None);
        assert_eq!(contradiction(&row(json!([["a-1", 0], ["a-2", 1]]), json!([])), &d).as_deref(), Some("its leg a-2 exited 1"));
        assert_eq!(contradiction(&row(json!([["a-1", 0]]), json!([])), &d).as_deref(), Some("its declared leg a-2 never ran"));
        assert!(contradiction(&row(json!([["a-1", 0], ["a-2", 0]]), json!([["x", 0]])), &d).unwrap().contains("no declared shard"));
        assert_eq!(contradiction(&json!({"rc": 0}), &d), None, "a row with no block of ours");
        assert_eq!(
            contradiction(&row(json!([["a-1", 0], ["a-2", 0], ["a-1", 1]]), json!([])), &d).as_deref(),
            Some("its leg a-1 exited 1"),
            "a failing second manifest entry must not hide behind an earlier 0"
        );
        assert_eq!(
            contradiction(&row(json!([["a-1", 0], ["a-2", 0], ["a-2", null]]), json!([])), &d).as_deref(),
            Some("its leg a-2 did not finish"),
            "an unfinished second manifest entry must not hide behind an earlier 0"
        );
    }

    #[test]
    fn duplicate_leg_entries_and_dot_slash_argv_paths_fail_closed() {
        let d = decl();
        let dup_entry = |legs: Value| json!({"name": "a", "key": "k", "legs": legs});
        for (legs, want) in [
            (json!([["a-1", 0], ["a-2", 0], ["a-1", 1]]), "its leg a-1 exited 1"),
            (json!([["a-1", 0], ["a-2", 0], ["a-2", null]]), "its leg a-2 did not finish"),
        ] {
            assert_eq!(verdict(&d[0], Some(&dup_entry(legs)), None, &Ok(())), Some(Err(want.into())));
        }
        assert_eq!(normalize_rel_path("./gate.sh").as_deref(), Some("gate.sh"));
        assert_eq!(normalize_rel_path("./scripts//sub/../gate.sh").as_deref(), Some("scripts/gate.sh"));
        assert_eq!(normalize_rel_path("../escape.sh"), None);
        assert_eq!(normalize_rel_path("/bin/sh"), None);
        let dot_run = runner(&json!({"argv": ["sh", "./gate.sh"]}), &["sh".into(), "./gate.sh".into()]);
        let base = [("gate.json", "1"), ("gate.sh", "2"), ("src/a/x.rs", "3")];
        let mut edited = base;
        edited[1] = ("gate.sh", "20");
        let k0 = keys(&entries(&base), &d, &dot_run, &rt("a"));
        let k1 = keys(&entries(&edited), &d, &dot_run, &rt("a"));
        assert!(d.iter().all(|s| k0[&s.name] != k1[&s.name]), "editing ./gate.sh must change every shard key");
    }

    #[test]
    fn is_evidence_requires_suite_true_and_valid_head_sha() {
        let head = "a".repeat(40);
        let tree = "b".repeat(40);
        let suite_command = json!({"source": "repo", "argv": ["sh", "gate.sh"], "protocol": "exit", "project": "p"});
        let argv = json!(["sh", "gate.sh"]);
        let make = |suite: bool, h: &str| {
            let mut row = json!({
                "v": 4, "event": "gate", "ts": "2026-12-22T00:00:00Z", "repo_id": "r",
                "head": h, "tree": tree, "dirty": false, "head_after": h, "tree_after": tree, "dirty_after": false,
                "interpreter": {"name": "fab-gate-mint", "version": "1", "language": "rust", "executable": "/bin/m"},
                "host": {"node": "n", "system": "Linux", "release": "6", "id": "1"},
                "argv": argv, "suite": suite, "status": "OK", "ran": null, "skipped": null, "rc": 0,
                "failures": [], "failures_unreadable": true, "base_check": null, "suite_command": suite_command,
                "shards": {"v": BLOCK_VERSION, "only": null, "runtime": rt("a"), "entries": [{"name": "a", "key": "k", "legs": [["a-1", 0]]}], "undeclared": [], "unread": null}
            });
            let id = gate_reuse::receipt_id(&row).unwrap();
            row["id"] = json!(id);
            row
        };
        assert!(is_evidence(&make(true, &head), &suite_command, &argv));
        assert!(!is_evidence(&make(false, &head), &suite_command, &argv), "non-suite receipt is not shard evidence");
        assert!(!is_evidence(&make(true, "not-a-sha"), &suite_command, &argv), "non-sha head is not shard evidence");
    }

    #[test]
    fn shell_dash_c_command_fails_closed_on_script_edits() {
        let d = decl();
        let base = [("gate.json", "1"), ("gate.sh", "2"), ("src/a/x.rs", "3"), ("src/b/y.rs", "4")];
        let mut script_edited = base;
        script_edited[1] = ("gate.sh", "20");
        let keys_for = |argv: &[&str], files: &[(&str, &str)]| {
            let owned: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            let run = runner(&json!({"argv": owned}), &owned);
            keys(&entries(files), &d, &run, &rt("a"))
        };
        for argv in [
            vec!["sh", "-c", "./gate.sh --fast"],
            vec!["bash", "-lc", "./gate.sh --fast"],
            vec!["/bin/sh", "-o", "errexit", "-c", "./gate.sh"],
            vec!["/usr/bin/env", "FOO=1", "bash", "-ec", "./gate.sh --fast"],
            vec!["env", "-S", "sh ./gate.sh"],
            vec!["python3", "-c", "import subprocess; subprocess.check_call(['./gate.sh'])"],
            vec!["node", "-e", "require('child_process').execFileSync('./gate.sh')"],
        ] {
            let k0 = keys_for(&argv, &base);
            let k1 = keys_for(&argv, &script_edited);
            assert!(
                d.iter().all(|s| k0[&s.name] != k1[&s.name]),
                "inline command {argv:?} must invalidate every shard key when gate.sh changes"
            );
        }

        // Direct script invocations whose own arguments contain `-c` or `-o` remain reusable across unrelated edits.
        let mut b_edited = base;
        b_edited[3] = ("src/b/y.rs", "40");
        for argv in [vec!["sh", "./gate.sh", "-c", "flag"], vec!["sh", "-o", "pipefail", "./gate.sh"]] {
            let k0 = keys_for(&argv, &base);
            let k1 = keys_for(&argv, &b_edited);
            assert_eq!(k0["a"], k1["a"], "direct script {argv:?} should still reuse shard a when only b changes");
            let k_script = keys_for(&argv, &script_edited);
            assert_ne!(k0["a"], k_script["a"], "direct script {argv:?} must still invalidate on gate.sh edit");
        }
    }
}
