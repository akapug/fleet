//! A declared gate's named shards and the receipts that stand for each one across trees: the gate's kept-verdict reuse.
//!
//! A project whose gate command is one long script (example-org's clockdag gate: 4-6 hours, sixty-odd legs) paid the whole run
//! again for a tree whose change reached one leg (owner 12-11 11:31Z: "can this be shorter ?"). gen3 kept a verdict by its
//! inputs in three places, and this module is their composition for the declared gate:
//!   * the key: land/cone_cache.py `audit_cone_digests` (a verdict's identity is the bytes it read, by declared `reads`
//!     globs, plus its runner and command, never a commit or its ancestry) and fabd/stepidentity.py (the same globs and
//!     canonical digest gen5 keeps in fleetd-fab's steps.rs, its glob now fleetd-infra's);
//!   * the reuse law: land/pushhook/pushtests.py's kept partial records (:1848 and :1924 at a760f49072: a refused run's
//!     greens stand, its reds are rerun, and the newest record for the same inputs decides, a newer red included). The
//!     rung's own partial record for a retried push is still not ported (tests/duty4_census_rulings.rs owes it);
//!   * the row: fabd/gatereceipt.py's receipt grammar, which binds an optional block into the content id.
//!
//! gen3's own sharded gate (fabd/gate.py `union_receipt`) never crossed trees: every shard row had to name the union's own
//! tree and nonce. Here a shard's receipt is keyed by its inputs, so it stands for any tree whose inputs match.
//!
//! THE DECLARATION (`gate.json` or the authored `gate` block): `"shards": [{"name", "legs", "reads", "live"?}, ...]`. The
//! legs are exact leg-manifest names (gate.leg_manifests), each in one shard: the declaration is the authoritative leg
//! set, and a shard is green only when every leg it declares ran and exited 0. A leg a run records that no shard declares
//! makes that run lend no green. A shard's inputs are the tracked entries its `reads` select (a literal path or
//! directory, or a glob: `*` within a component, `**` across them), plus `gate.json` and every tracked file the command
//! names (its script), so a change to the gate itself is a change to every shard. A `live` shard (an estate, a node or
//! a clock in its verdict: gen3 pushtests.py :1935-1938) never stands on another tree's receipt, and `fab gate` always
//! runs it.
//!
//! THE KEY of a shard at a tree: sha256 of the canonical JSON of its name, the whole shards declaration, the command
//! (this minter, the declared suite command and the pinned argv), the runtime identity the run stood on (the runner,
//! toolchain and sandbox digests of fleetd-fab steps.rs `IdentityContext`, measured by the mint on the node; gen3
//! pushtests.py :1886 bound a kept record to its runtime) and its inputs (path, mode, object id). The mint writes each
//! shard's leg exits into the receipt's `shards` block, inside the content id, even with reuse off. The runtime and keys
//! are recorded only when reuse is on and the inputs read. The land recomputes every key from the pushed tree under the
//! newest keyed receipt's runtime, so a receipt of another runtime stands for nothing and a key is only where to look.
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

/// One declared shard: its name, the exact legs it is (every one must run and finish green for it to stand), the
/// tracked files it reads, and whether it is live (its verdict depends on the node, an estate or the clock as much as on
/// its inputs, gen3 pushtests.py :1935-1938: it never stands on another tree's receipt).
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

/// A read pattern: a normalized repository-relative path whose `**` is a whole component (gen3 stepidentity `_path`).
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

/// Whether `v` is a runtime identity as the mint records it: `{"runner", "toolchain", "sandbox"}`, each a sha256 of the
/// bytes the run stood on (fleetd-fab steps.rs `IdentityContext`'s three digests; gen3 pushtests.py :1886 required the
/// rung's own runtime of a kept record).
pub fn is_runtime(v: &Value) -> bool {
    v.as_object().is_some_and(|o| {
        o.len() == 3
            && ["runner", "toolchain", "sandbox"].iter().all(|k| o.get(*k).and_then(Value::as_str).is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit())))
    })
}

/// Each shard's key at a tree whose entries are `entries`, run by `runner` under the runtime identity `runtime`.
pub fn keys(entries: &[Entry], shards: &[NamedShard], runner: &Value, runtime: &Value) -> BTreeMap<String, String> {
    let argv: BTreeSet<&str> = runner.get("argv").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let declaration = declaration_json(shards);
    shards
        .iter()
        .map(|shard| {
            let inputs: Vec<Value> = entries
                .iter()
                .filter(|(path, _, _)| path == DECLARED || argv.contains(path.as_str()) || shard.reads.iter().any(|r| selects(path, r)))
                .map(|(path, mode, oid)| json!([path, mode, oid]))
                .collect();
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

/// Why a whole receipt that says OK is contradicted by its own named-leg results, if it is: a declared leg that exited
/// non-zero, never finished or never ran, or a leg no shard declares. `None` for a row with no block of ours.
pub fn contradiction(row: &Value, shards: &[NamedShard]) -> Option<String> {
    let block = row.get(FIELD).filter(|b| b.get("v").and_then(Value::as_i64) == Some(BLOCK_VERSION))?;
    if let Some(leg) = block.get("undeclared").and_then(Value::as_array).and_then(|u| u.first()) {
        return Some(format!("it recorded leg {}, which no declared shard names", leg.get(0).and_then(Value::as_str).unwrap_or("?")));
    }
    let got = recorded(block);
    for leg in shards.iter().flat_map(|s| s.legs.iter()) {
        match got.iter().find(|(n, _)| n == leg) {
            None => return Some(format!("its declared leg {leg} never ran")),
            Some((_, Some(0))) => {}
            Some((_, Some(rc))) => return Some(format!("its leg {leg} exited {rc}")),
            Some((_, None)) => return Some(format!("its leg {leg} did not finish")),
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

/// Whether `row` may carry shard verdicts for this declared command: a receipt of it, on a clean unmoved checkout, holding
/// a keyed block of this grammar with a runtime identity. Anything else is no evidence of a shard.
pub fn is_evidence(row: &Value, suite_command: &Value, argv: &Value) -> bool {
    of_command(row, suite_command, argv)
        && row.get("dirty") == Some(&Value::Bool(false))
        && row.get("dirty_after") == Some(&Value::Bool(false))
        && row.get("head_after") == row.get("head")
        && row.get("tree_after") == row.get("tree")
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
        match got.iter().find(|(n, _)| n == leg) {
            None => return Some(Err(format!("its leg {leg} did not run"))),
            Some((_, Some(0))) => {}
            Some((_, Some(rc))) => return Some(Err(format!("its leg {leg} exited {rc}"))),
            Some((_, None)) => return Some(Err(format!("its leg {leg} did not finish"))),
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
    let runtime = rows
        .iter()
        .filter(|(_, r)| is_evidence(r, ask.suite_command, &argv))
        .max_by_key(|(_, r)| ts(r))
        .and_then(|(_, r)| r.get(FIELD).and_then(|b| b.get("runtime")).cloned());
    let want = runtime.as_ref().map(|rt| keys(&entries, ask.shards, &runner(ask.suite_command, ask.argv), rt));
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
            // A whole run of this very tree that went red or stopped, with no keyed leg record of ours: its verdict is
            // every shard's, red (codex read of e28f4b9481, finding 3).
            let green = rc_of(row) == Some(0) && row.get("status").and_then(Value::as_str) == Some("OK");
            if exact && of_command(row, ask.suite_command, &argv) && only_of(row).is_none() && !green {
                let why = format!("its whole run of this tree is {} (rc {}) with no leg record", row.get("status").and_then(Value::as_str).unwrap_or("?"), rc_of(row).map_or("None".into(), |c| c.to_string()));
                for shard in ask.shards {
                    offer(&shard.name, ts(row), id, Err(why.clone()));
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
            if entry.and_then(|e| e.get("key")).and_then(Value::as_str) != want.get(&shard.name).map(String::as_str) {
                continue;
            }
            if let Some(got) = verdict(shard, entry, only.as_deref(), &trust) {
                offer(&shard.name, ts(row), id, got);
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
    }
}
