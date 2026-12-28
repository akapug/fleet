
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use fleetd_infra::fs::{open_no_follow, LockGuard};
use fleetd_infra::guardmodes::{GuardModes, TurnedDown};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::Settlement;
use crate::effects::ValidatedEffect;
use crate::host::{Fault, RuleAnswer, RuleVerdict};
use crate::Event;

const CAUGHT: &[(&str, &str)] = &[(
    "hub-cost",
    "heavy or unbounded work starting on the machine every seat shares: a shape the cost book measured or the start \
     table declared over hub_cost.heavy_cpu_s, a test run started on another machine through ssh outside a fab \
     admission, or a scan past hub_cost.scan_max_entries \u{2014} evidence: the call's own argv against the book's \
     cells and the scan bound",
)];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tally {
    /// The rung that refused, or the missing lines' rung (`brief-lines` for several).
    pub rung: Option<String>,
    /// The missing lines' checks, in the order the seat reads them (with the refusing rung first beside a refusal).
    pub checks: Vec<String>,
    /// Rungs that could not tell.
    pub through: Vec<String>,
    /// Non-sensitive structured cause/fact tokens for non-`Rule` `through` rungs (`fault`, `fact`, `cause`).
    pub through_facts: BTreeMap<String, Vec<(String, String)>>,
    /// Rungs that rewrote the call.
    pub rewrites: Vec<String>,
    /// The caller's seat (`friction._seat`).
    pub seat: Option<String>,
    /// `friction.bypass_prefix`.
    pub prefix: String,
    /// The refusing rule's own name for the table cell that fired (a hub-cost refusal's cost-book or
    /// start-table key), recorded on the row's `facts.cell` so a census groups refusals by shape.
    pub cell: Option<String>,
    /// The refusals the owner's `judge.guard_modes` took out of this call: each is a row, none a refusal.
    pub turned: Vec<TurnedDown>,
    /// PreToolUse refusals noted and passed under a proven owner-opened turn (`hooks.owner_turn_pass_kinds`).
    pub owner_passes: Vec<crate::owner_turn_pass::OwnerPass>,
}

impl Tally {
    pub fn of(answers: &[RuleAnswer], tool: Option<&str>, capacity: &[String], prefix: &str) -> Tally {
        let mut tally = Tally { prefix: prefix.to_string(), ..Tally::default() };
        let mut missing: Vec<(String, Vec<String>)> = Vec::new();
        let checks = |missing: &[(String, Vec<String>)]| {
            let mut out: Vec<String> = Vec::new();
            for check in missing.iter().flat_map(|(_, c)| c) {
                if !out.contains(check) {
                    out.push(check.clone());
                }
            }
            out
        };
        for answer in answers {
            let id = answer.id.as_str();
            match &answer.verdict {
                RuleVerdict::Refuse { name, cell, .. } => {
                    let rung = name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| id.to_string());
                    if !missing.is_empty() {
                        tally.checks = std::iter::once(rung.clone()).chain(checks(&missing)).collect();
                    }
                    tally.cell = cell.clone().filter(|c| !c.is_empty());
                    tally.rung = Some(rung);
                    return tally;
                }
                RuleVerdict::Missing { lines, name, .. } => {
                    let rung = name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| id.to_string());
                    missing.push((rung, lines.iter().map(|l| l.check.clone()).collect()));
                }
                RuleVerdict::CannotDecide { fault: Fault::Rule, .. } => tally.through.push(id.to_string()),
                RuleVerdict::CannotDecide { fault: Fault::Threw, why } => {
                    let mutating = crate::hosted::MUTATING_RUNGS.contains(&id);
                    if mutating || tool.is_some_and(|t| crate::hosted::EDIT_TOOLS.contains(&t)) || !capacity.iter().any(|c| c == id) {
                        tally.through.push(id.to_string());
                        let facts = cannot_decide_facts(Fault::Threw, why);
                        if !facts.is_empty() {
                            tally.through_facts.entry(id.to_string()).or_insert(facts);
                        }
                    }
                }
                // Any other fault reaches this tally only from a write the composer let through with a note.
                RuleVerdict::CannotDecide { fault, why } => {
                    tally.through.push(id.to_string());
                    let facts = cannot_decide_facts(*fault, why);
                    if !facts.is_empty() {
                        tally.through_facts.entry(id.to_string()).or_insert(facts);
                    }
                }
                RuleVerdict::Prefix { text } if !text.is_empty() => tally.rewrites.push(id.to_string()),
                RuleVerdict::Rewrite { fields, command, prefix, .. }
                    if (!fields.is_empty() || command.is_some() || !prefix.is_empty())
                        && !tally.rewrites.iter().any(|r| r == id) =>
                {
                    tally.rewrites.push(id.to_string());
                }
                _ => {}
            }
        }
        if !missing.is_empty() {
            tally.rung = Some(if missing.len() == 1 { missing[0].0.clone() } else { "brief-lines".to_string() });
            tally.checks = checks(&missing);
        }
        tally
    }

    /// A refusal with no rule answers before it (`judge.max_command_chars`'s, ahead of every rung).
    pub fn refused(rung: &str, prefix: &str) -> Tally {
        Tally { rung: Some(rung.to_string()), prefix: prefix.to_string(), ..Tally::default() }
    }

    /// [`GuardModes::stands`] for a refusal that comes once the notes are composed: what is left of it joins them.
    pub fn stands(&mut self, modes: &GuardModes, rung: &str, reason: String, notes: &mut Vec<String>) -> Option<String> {
        let before = self.turned.len();
        let refusal = modes.stands(rung, reason, &mut self.turned);
        notes.extend(self.turned[before..].iter().filter_map(|t| t.said.clone()));
        refusal
    }

    /// Whether the call writes any row of its own (the seat is looked up only then).
    pub fn writes(&self) -> bool {
        self.rung.is_some()
            || !self.through.is_empty()
            || !self.rewrites.is_empty()
            || !self.owner_passes.is_empty()
            || !self.turned.is_empty()
    }
}

/// Extract the failing fact name from a `FactUnresolved` or `UndeclaredFact` error message as a safe ledger token.
fn unresolved_fact_name(why: &str) -> Option<String> {
    if let Some(rest) = why.strip_prefix("fact ") {
        if let Some((name, _)) = rest.split_once(':') {
            let name = name.trim();
            if token(name) {
                return Some(name.to_owned());
            }
        }
    }
    if let Some((_, tail)) = why.split_once("undeclared fact \"") {
        if let Some((name, _)) = tail.split_once('"') {
            let name = name.trim();
            if token(name) {
                return Some(name.to_owned());
            }
        }
    }
    if let Some((_, tail)) = why.split_once("no reader registered for fact \"") {
        if let Some((name, _)) = tail.split_once('"') {
            let name = name.trim();
            if token(name) {
                return Some(name.to_owned());
            }
        }
    }
    if let Some((_, tail)) = why.split_once("fact ") {
        if let Some((name, _)) = tail.split_once(':') {
            let name = name.trim();
            if token(name) {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Classify a non-`Rule` `CannotDecide` reason into a safe, value-free friction token.
fn cannot_decide_cause(fault: Fault, why: &str) -> Option<String> {
    match fault {
        Fault::FactUnresolved => {
            if why.contains("exceeds cap") {
                Some("exceeds-cap".into())
            } else if why.contains("exceeds limit") {
                Some("exceeds-limit".into())
            } else if why.contains("rule's runtime") || why.contains("fact_weight") {
                Some("fact-weight".into())
            } else if why.contains("reader panicked") {
                Some("reader-panicked".into())
            } else if why.contains("invalid args") {
                Some("invalid-args".into())
            } else if why.contains("no reader registered") {
                Some("no-reader".into())
            } else if why.contains("a rule is handed") {
                Some("command-too-long".into())
            } else if why.contains("out of step") {
                Some("slots-out-of-step".into())
            } else if why.contains("timed out") || why.contains("deadline") {
                Some("timeout".into())
            } else {
                None
            }
        }
        Fault::Wall => {
            if why.starts_with(crate::apart::LATE) {
                Some("call-deadline".into())
            } else if why.starts_with(crate::apart::FROZEN) {
                Some("frozen".into())
            } else {
                Some("wall-budget".into())
            }
        }
        Fault::Threw => {
            let cls = why.split(':').next().map(str::trim).unwrap_or("");
            token(cls).then(|| cls.to_owned())
        }
        _ => None,
    }
}

fn cannot_decide_facts(fault: Fault, why: &str) -> Vec<(String, String)> {
    if fault == Fault::Rule {
        return Vec::new();
    }
    let mut facts = vec![("fault".to_owned(), fault.name().to_owned())];
    if matches!(fault, Fault::FactUnresolved | Fault::UndeclaredFact) {
        if let Some(fact) = unresolved_fact_name(why) {
            facts.push(("fact".to_owned(), fact));
        }
    }
    if let Some(cause) = cannot_decide_cause(fault, why) {
        facts.push(("cause".to_owned(), cause));
    }
    facts
}

/// `friction._token`: `[A-Za-z0-9][A-Za-z0-9._:-]{0,63}` — THE definition lives in `fleetd_infra::friction`
/// (the ledger fold `fleet friction` and the mood ask-row facts share); this re-export keeps every writer's call.
pub fn token(v: &str) -> bool {
    fleetd_infra::friction::token(v)
}

fn tok(v: Option<&str>) -> PyJson {
    v.filter(|s| token(s)).map_or(PyJson::Null, PyJson::str)
}

/// `whyscreen.why_text`'s character filter and cap, for the ledger's own text.
fn screened(text: &str, cap: usize) -> Option<String> {
    let line: String = text.chars().filter(|c| (' '..='~').contains(c)).collect();
    let line = line.trim();
    if line.is_empty() || cap < 8 {
        return None;
    }
    if line.len() <= cap {
        return Some(line.to_string());
    }
    Some(format!("{}...", line[..cap - 3].trim_end()))
}

/// `judge.GATES`: the guard a refusal on the event counts against; any other event is its own name.
fn guard(event: Event) -> &'static str {
    match event {
        Event::PreToolUse => "argv-guard",
        Event::Stop => "stop-guard",
        other => other.as_str(),
    }
}

/// One row (`friction._record`), compact JSON in one append, 0600.
struct Row<'a> {
    guard: &'a str,
    reason: Option<&'a str>,
    session: Option<&'a str>,
    seat: Option<&'a str>,
    kind: Option<&'a str>,
    /// How many calls the row stands for; only a counted rewrite is more than one.
    n: i64,
    facts: Vec<(String, PyJson)>,
    caught: Option<String>,
}

/// The least seconds between two rows of one rewriting rung.
const REWRITE_ROW_S: f64 = 300.0;

/// Count one rewrite: Some(n) when a row is due, n the calls since the last one. The first is written at once; what a
/// stopped resident still held (under [`REWRITE_ROW_S`] of them) is lost.
fn count_rewrite(global_dir: &Path, reason: &str, at: f64) -> Option<i64> {
    static HELD: Mutex<BTreeMap<(PathBuf, String), (i64, f64)>> = Mutex::new(BTreeMap::new());
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let (n, wrote) = held.entry((global_dir.to_path_buf(), reason.to_owned())).or_insert((0, f64::NEG_INFINITY));
    *n += 1;
    if (at - *wrote).abs() < REWRITE_ROW_S {
        return None;
    }
    *wrote = at;
    Some(std::mem::take(n))
}

fn try_append(global_dir: &Path, row: Row<'_>, at: f64) -> Result<(), String> {
    if !token(row.guard) {
        return Err(format!("invalid friction guard {:?}", row.guard));
    }
    let id = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("random id: {e}"))?;
    let mut doc = PyJson::obj([
        ("id", PyJson::str(&id.iter().map(|b| format!("{b:02x}")).collect::<String>())),
        ("ts", PyJson::str(&UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds))),
        ("guard", PyJson::str(row.guard)),
        ("seat", tok(row.seat)),
        ("session", tok(row.session)),
        ("reason", tok(row.reason)),
    ]);
    if let Some(kind) = row.kind {
        doc.set("kind", PyJson::str(kind));
    }
    if row.n > 1 {
        doc.set("n", PyJson::Int(row.n.to_string()));
    }
    if !row.facts.is_empty() {
        doc.set("facts", PyJson::Object(row.facts));
    }
    if let Some(caught) = row.caught {
        doc.set("caught", PyJson::Str(caught));
    }
    write_line(global_dir, &doc)
}

pub(crate) struct Counted<'a> {
    pub guard: &'a str,
    pub reason: Option<&'a str>,
    pub session: Option<&'a str>,
    pub seat: Option<&'a str>,
    pub rawcwd: Option<&'a str>,
    pub facts: Vec<(String, PyJson)>,
    pub hit: Vec<(String, PyJson)>,
    pub why: Option<String>,
}

/// Append one [`Counted`] row; Err names why nothing was written.
pub(crate) fn try_append_counted(global_dir: &Path, c: Counted<'_>, at: f64) -> Result<(), String> {
    if !token(c.guard) {
        return Err(format!("invalid friction guard {:?}", c.guard));
    }
    let id = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("random id: {e}"))?;
    let mut doc = PyJson::obj([
        ("id", PyJson::str(&id.iter().map(|b| format!("{b:02x}")).collect::<String>())),
        ("ts", PyJson::str(&UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds))),
        ("guard", PyJson::str(c.guard)),
        ("seat", tok(c.seat)),
        ("session", tok(c.session)),
        ("reason", tok(c.reason)),
    ]);
    if let Some(cwd) = c.rawcwd.filter(|p| p.starts_with('/') && !p.contains('\0') && p.len() <= 4096) {
        doc.set("rawcwd", PyJson::str(cwd));
    }
    if !c.facts.is_empty() {
        doc.set("facts", PyJson::Object(c.facts));
    }
    for (k, v) in c.hit {
        doc.set(&k, v);
    }
    if let Some(why) = c.why {
        doc.set("why", PyJson::Str(why));
    }
    write_line(global_dir, &doc)
}

/// The one append every row takes: `<global>/.state/friction.jsonl`, one line in one write, 0600.
fn write_line(global_dir: &Path, doc: &PyJson) -> Result<(), String> {
    let dest = global_dir.join(".state").join("friction.jsonl");
    std::fs::create_dir_all(global_dir.join(".state")).map_err(|e| format!("mkdir .state: {e}"))?;
    let mut f = super::append_to(&dest, OpenOptions::new().mode(0o600))
        .ok_or_else(|| format!("cannot open {} for append", dest.display()))?;
    f.write_all(format!("{}\n", pyjson::dumps(doc)).as_bytes())
        .map_err(|e| format!("write {}: {e}", dest.display()))
}

fn append(global_dir: &Path, row: Row<'_>, at: f64) {
    let _ = try_append(global_dir, row, at);
}

fn row_from_effect<'a>(effect: &'a ValidatedEffect, seat: Option<&'a str>, why_max_chars: usize) -> Option<Row<'a>> {
    let arg = |k: &str| effect.args.get(k).and_then(Value::as_str);
    Some(Row {
        guard: arg("guard")?,
        reason: arg("reason"),
        session: arg("session").filter(|v| !v.is_empty()),
        seat,
        kind: arg("kind").filter(|v| !v.is_empty()),
        n: 1,
        facts: safe_facts(effect.args.get("facts").and_then(Value::as_object), why_max_chars),
        caught: None,
    })
}

pub(crate) fn try_append_effect(global_dir: &Path, effect: &ValidatedEffect, seat: Option<&str>, at: f64) -> Result<(), String> {
    let row = row_from_effect(effect, seat, 160).ok_or("friction_record missing guard")?;
    try_append(global_dir, row, at)
}

// Only these labels may cross the ledger boundary, in either direction. Six arguments plus
// a truncation marker fit the ledger's 64-byte token even for the longest labels.
const PROGRAMS: &[&str] = &[
    "awk", "bash", "cargo", "cat", "cd", "cp", "curl", "cv", "du", "fab", "find", "fleet", "git", "go", "grep",
    "head", "jq", "ls", "make", "mv", "node", "npm", "pnpm", "ps", "pytest", "python", "python3", "rg",
    "rm", "rsync", "rustc", "sed", "sh", "sort", "ssh", "tail", "tar", "wc", "xargs", "other",
];
const MAX_ARGS: usize = 6;

/// A refusal is one observation, not one per pipeline stage. Skip a leading directory change;
/// the first local command is a description of the request, not attribution to a specific stage.
fn command_shape(text: &str) -> Option<String> {
    use fleetd_infra::shell::{read_local_routes, ShellReadConfig};
    if text.len() > 32 * 1024 {
        return None;
    }
    let read = read_local_routes(text, ShellReadConfig::default()).ok()?;
    let mut commands = read.commands.iter().filter(|c| !c.words.is_empty());
    let first = commands.next()?;
    let cmd = if first.program() == "cd" { commands.next().unwrap_or(first) } else { first };
    let program = PROGRAMS.iter().copied().find(|&p| p == cmd.program()).unwrap_or("other");
    let mut args = Vec::new();
    for word in cmd.args().iter().take(MAX_ARGS) {
        let text = word.text.as_str();
        args.push(if word.dynamic {
            "arg"
        } else if text.starts_with('-') && text.contains('=') {
            "option"
        } else if text.starts_with('-') {
            "flag"
        } else if word.glob {
            "glob"
        } else if text.contains('/') {
            "path"
        } else {
            "arg"
        });
    }
    if cmd.args().len() > MAX_ARGS {
        args.push("more");
    } else if args.is_empty() {
        args.push("none");
    }
    Some(format!("{program}:{}", args.join(".")))
}

/// A token alone is not safe: even a credential could pass that test.
pub(crate) fn valid_shape(shape: &str) -> bool {
    let Some((program, args)) = shape.split_once(':') else { return false };
    PROGRAMS.contains(&program) && (args == "none" || args.split('.').enumerate().all(|(i, arg)| {
        (i < MAX_ARGS && matches!(arg, "arg" | "flag" | "option" | "glob" | "path")) || (i == MAX_ARGS && arg == "more")
    }))
}

/// A row's safe facts (`_record`): token texts, screened `cell` ids (trigger/cost-book keys up to `why_max_chars`),
/// and `repeat` when it is a count of two or more.
fn safe_facts(facts: Option<&Map<String, Value>>, why_max_chars: usize) -> Vec<(String, PyJson)> {
    let mut out = Vec::new();
    for (k, v) in facts.into_iter().flatten() {
        match v {
            Value::String(s) if k == "cell" => {
                if let Some(cell) = screened(s, why_max_chars) {
                    out.push((k.clone(), PyJson::str(&cell)));
                }
            }
            Value::String(s) if k != "shape" && token(s) => out.push((k.clone(), PyJson::str(s))),
            Value::Number(n) if k == "repeat" && n.as_i64().is_some_and(|r| r >= 2) => out.push((k.clone(), PyJson::from(v))),
            _ => {}
        }
    }
    out
}

/// Whether settlement writes this effect itself: a rule's `friction_record`, committed with the answer.
pub fn owns(effect: &ValidatedEffect) -> bool {
    effect.op == "friction_record"
}

/// The call's rows, written with its answer (crate::settle::committed). `why_max_chars` is `friction.why_max_chars`.
pub fn committed(global_dir: &Path, s: &Settlement, why_max_chars: usize) {
    let t = &s.friction;
    let text = |key: &str| s.payload.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
    let session = text("session_id");
    let guard = guard(s.event);
    let seat = t.seat.as_deref();
    if fleetd_infra::friction::is_synthetic_probe_fields(seat, session, text("tool_use_id")) {
        return;
    }
    for name in &t.through {
        let reason = format!("{}cant-tell.{name}", t.prefix);
        let facts = t
            .through_facts
            .get(name)
            .map(|items| {
                items
                    .iter()
                    .filter(|(_, v)| token(v))
                    .map(|(k, v)| (k.clone(), PyJson::str(v)))
                    .collect()
            })
            .unwrap_or_default();
        append(global_dir, Row { guard, reason: Some(&reason), session, seat, kind: None, n: 1, facts, caught: None }, s.at);
    }
    for down in &t.turned {
        let reason = down.reason(&t.prefix);
        let mut facts: Vec<(String, PyJson)> = down.facts().into_iter().map(|(k, v)| (k.to_owned(), PyJson::str(v))).collect();
        if let Some(id) = text("tool_use_id").filter(|v| token(v)) {
            facts.push(("tool_use_id".to_string(), PyJson::str(id)));
        }
        append(global_dir, Row { guard, reason: Some(&reason), session, seat, kind: None, n: 1, facts, caught: None }, s.at);
    }
    match (&t.rung, s.event) {
        (Some(rung), Event::PreToolUse | Event::Stop) => {
            let tool = text("tool_name").filter(|v| token(v));
            let reason: Vec<&str> = [Some(s.event.as_str()), tool, Some(rung.as_str()).filter(|r| token(r))].into_iter().flatten().collect();
            let reason = reason.join(":");
            let mut facts = Vec::new();
            if !t.checks.is_empty() && t.checks != [rung.clone()] {
                let checks = t.checks.join(".");
                if token(&checks) {
                    facts.push(("checks".to_string(), PyJson::str(&checks)));
                }
            }
            if let Some(cell) = t.cell.as_deref().and_then(|c| screened(c, why_max_chars)) {
                facts.push(("cell".to_string(), PyJson::str(&cell)));
            }
            if let Some(id) = text("tool_use_id").filter(|v| token(v)) {
                facts.push(("tool_use_id".to_string(), PyJson::str(id)));
            }
            if s.event == Event::PreToolUse && matches!(tool, Some("Bash" | "Monitor")) {
                if let Some(shape) = s.payload.get("tool_input").and_then(|input| input.get("command"))
                    .and_then(Value::as_str).and_then(command_shape)
                {
                    facts.push(("shape".into(), PyJson::Str(shape)));
                }
            }
            let caught = CAUGHT.iter().find(|(r, _)| r == rung).and_then(|(_, c)| screened(c, why_max_chars));
            append(global_dir, Row { guard, reason: Some(&reason), session, seat, kind: None, n: 1, facts, caught }, s.at);
        }
        (None, Event::PreToolUse) if !t.rewrites.is_empty() => {
            for name in &t.rewrites {
                let reason = format!("{}rewrite.{name}", t.prefix);
                if let Some(n) = count_rewrite(global_dir, &reason, s.at) {
                    // A counted row is no one seat's: it stands for every seat's calls.
                    let row = Row { guard, reason: Some(&reason), session: None, seat: None, kind: Some("rewrite"), n, facts: Vec::new(), caught: None };
                    append(global_dir, row, s.at);
                }
            }
        }
        _ => {}
    }
    if s.event == Event::PreToolUse && !t.owner_passes.is_empty() {
        let tool = text("tool_name").filter(|v| token(v));
        for pass in &t.owner_passes {
            let reason: Vec<&str> = [
                Some(s.event.as_str()),
                tool,
                Some(pass.rule.as_str()).filter(|r| token(r)),
            ]
            .into_iter()
            .flatten()
            .collect();
            let reason = reason.join(":");
            let mut facts = Vec::new();
            if token(&pass.rule) {
                facts.push(("rule".to_string(), PyJson::str(&pass.rule)));
            }
            if token(&pass.guard_kind) {
                facts.push(("guard_kind".to_string(), PyJson::str(&pass.guard_kind)));
            }
            if let Some(rec) = screened(&pass.owner_record_id, why_max_chars) {
                facts.push(("owner_record_id".to_string(), PyJson::str(&rec)));
            }
            if let Some(id) = text("tool_use_id").filter(|v| token(v)) {
                facts.push(("tool_use_id".to_string(), PyJson::str(id)));
            }
            append(
                global_dir,
                Row {
                    guard,
                    reason: Some(&reason),
                    session,
                    seat,
                    kind: Some("owner_pass"),
                    n: 1,
                    facts,
                    caught: None,
                },
                s.at,
            );
        }
    }
    for effect in s.after.iter().filter(|e| owns(e)) {
        if let Some(mut row) = row_from_effect(effect, seat, why_max_chars) {
            // As for a refusal above, only ledger-owned text can become `caught`.
            if row.guard == "argv-guard" && row.reason.is_some_and(|r| r.strip_prefix(&t.prefix) == Some("observe.hub-cost")) {
                let harm = match effect.args.get("facts").and_then(|f| f.get("branch")).and_then(Value::as_str) {
                    Some("cv") => Some("a corpus-wide CV operation on the shared hub"),
                    Some("search") => Some("a built-in search tool's walk from a root outside one git checkout (hub_cost.unsettled_recursive)"),
                    _ => None,
                };
                row.caught = harm.and_then(|text| screened(text, why_max_chars));
            }
            append(global_dir, row, s.at);
        }
    }
}

pub const FIRST_ROW_MAX: usize = 64 * 1024;
/// Default retention window in days (`friction.retain_days`).
pub const DEFAULT_RETAIN_DAYS: i64 = 29;
const ROTATE_LOCK_WAIT: Duration = Duration::from_secs(5);
const ROTATE_LOCK_STEP: Duration = Duration::from_millis(5);

fn utc_day(epoch: i64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days(epoch.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn day_epoch(day: &str) -> Option<i64> {
    let (y, m, d) = fleetd_infra::time::parse_date(day)?;
    Some(fleetd_infra::time::days_from_civil(y, m, d) * 86_400)
}

fn parse_ts_day(ts: &str) -> Option<String> {
    let parsed = UtcTimestamp::parse_iso_utc(ts.trim())?;
    Some(utc_day(parsed.as_unix_f64().floor() as i64))
}

fn first_day(dest: &Path) -> Option<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match open_no_follow(dest, &mut opts, true) {
        Ok(f) => f,
        Err(_) => return None, // fail-open-allow: first_day falls back to mtime on unreadable file
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut buf = Vec::new();
    if file.take(FIRST_ROW_MAX as u64).read_to_end(&mut buf).is_err() {
        return None;
    }
    let nl = buf.iter().position(|&b| b == b'\n')?;
    let line = std::str::from_utf8(&buf[..nl]).ok()?;
    let doc: Value = fleetd_infra::json::decode(line.as_bytes()).ok()?;
    let ts = doc.get("ts").and_then(Value::as_str)?;
    parse_ts_day(ts)
}

fn mtime_day(meta: &fs::Metadata) -> Option<String> {
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(utc_day(dur.as_secs() as i64))
}

/// Close the live friction ledger into `<base>.<YYYY-MM-DD>` of the UTC day its first row began
/// (clamped to yesterday if older than retention), never overwriting an existing generation, and
/// prune regular date-named archives (plus pre-day `.1`) whose name and mtime are both past
/// `keep_days`.
pub fn rotate(base: &Path, now: f64, keep_days: i64) -> Result<Option<PathBuf>, String> {
    let keep = keep_days.max(0);
    let today_str = utc_day(now.floor() as i64);
    let today = day_epoch(&today_str).ok_or_else(|| "invalid rotation timestamp".to_string())?;
    if let Some(parent) = base.parent() {
        if !parent.exists() {
            return Ok(None);
        }
    }
    let pre = match fs::symlink_metadata(base) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("lstat {}: {e}", base.display())),
    };
    if !matches!(first_day(base).or_else(|| mtime_day(&pre)).as_deref().and_then(day_epoch), Some(e) if e < today) {
        return Ok(None);
    }
    let lock_path = PathBuf::from(format!("{}.lock", base.display()));
    let _held = LockGuard::exclusive_until(&lock_path, Instant::now() + ROTATE_LOCK_WAIT, ROTATE_LOCK_STEP)
        .map_err(|e| format!("friction-rotate lock {}: {e}", lock_path.display()))?;
    let meta = match fs::symlink_metadata(base) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("lstat {}: {e}", base.display())),
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    let first = first_day(base).or_else(|| mtime_day(&meta));
    let mut at = match first.as_deref().and_then(day_epoch) {
        Some(epoch) => epoch,
        None => return Ok(None),
    };
    if at < today - keep * 86_400 {
        at = today - 86_400;
    }
    while at < today {
        let candidate = PathBuf::from(format!("{}.{}", base.display(), utc_day(at)));
        let occupied = match fs::symlink_metadata(&candidate) {
            Ok(_) => true,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(format!("lstat {}: {e}", candidate.display())),
        };
        if !occupied {
            fs::rename(base, &candidate).map_err(|e| format!("rename {} -> {}: {e}", base.display(), candidate.display()))?;
            prune(base, now, keep, Some(&candidate));
            return Ok(Some(candidate));
        }
        at += 86_400;
    }
    Ok(None)
}

fn prune(base: &Path, now: f64, keep_days: i64, just_closed: Option<&Path>) {
    let cutoff = utc_day(now.floor() as i64 - keep_days * 86_400);
    let Some(dir) = base.parent() else {
        return;
    };
    let Some(base_name) = base.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{base_name}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(other) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some(suffix) = other.strip_prefix(&prefix) else {
            continue;
        };
        let full = dir.join(&other);
        if just_closed.is_some_and(|p| p == full) {
            continue;
        }
        if suffix != "1" {
            let valid_old = day_epoch(suffix).is_some() && suffix < cutoff.as_str();
            if !valid_old {
                continue;
            }
        }
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_file() && mtime_day(&meta).is_some_and(|d| d < cutoff) {
            let _ = fs::remove_file(&full);
        }
    }
}

/// Ordered list of readable ledger generations (`[closed..., live]`) within `[since, now]` and `keep_days`.
pub fn generations(base: &Path, since: Option<f64>, now: f64, keep_days: i64) -> Vec<PathBuf> {
    let keep = keep_days.max(0);
    let today = day_epoch(&utc_day(now.floor() as i64)).unwrap_or(0);
    let floor = today - keep * 86_400;
    let start = match since.and_then(|s| day_epoch(&utc_day(s.floor() as i64))) {
        Some(s) => s.max(floor),
        None => floor,
    };
    let mut out = Vec::new();
    let mut at = start;
    while at <= today {
        let candidate = PathBuf::from(format!("{}.{}", base.display(), utc_day(at)));
        if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_file()) {
            out.push(candidate);
        }
        at += 86_400;
    }
    if fs::symlink_metadata(base).is_ok_and(|m| m.file_type().is_file()) {
        out.push(base.to_path_buf());
    }
    out
}

/// Resident friction tick rotation (`frictionloop.py Owner.rotate`): returns report lines without losing the tick.
pub fn tick_rotate(base: &Path, now: f64, keep_days: i64) -> Vec<String> {
    match rotate(base, now, keep_days) {
        Ok(Some(closed)) => {
            let name = closed
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            vec![format!("friction ledger: closed {name}")]
        }
        Ok(None) => Vec::new(),
        Err(why) => vec![format!("friction ledger: rotation FAILED ({why})")],
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-friction-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rewrites_are_counted_in_few_rows_and_none_is_lost() {
        let dir = fresh_dir("rewrites");
        let rows: Vec<i64> = (0..700).filter_map(|s| count_rewrite(&dir, "bypass:rewrite.hub-cost", 1000.0 + f64::from(s))).collect();
        assert_eq!(rows, [1, 300, 300], "one row at once, then one each {REWRITE_ROW_S} s, with its count");
        assert_eq!(count_rewrite(&dir, "bypass:rewrite.other", 1000.0), Some(1), "another rung has its own count");
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: refusal: release probes deny on every certify tick; recording them fabricates ~73/day hub-cost refusals.
    #[test]
    fn synthetic_hook_decision_probe_is_not_recorded_while_real_seat_is() {
        let dir = fresh_dir("probe-filter");
        let make = |seat: &str, session: &str, tool_use_id: &str| {
            let payload: Map<String, Value> = serde_json::from_value(serde_json::json!({
                "hook_event_name": "PreToolUse",
                "session_id": session,
                "tool_name": "Bash",
                "tool_input": {"command": "find / -name hook-probe-x"},
                "tool_use_id": tool_use_id,
            }))
            .unwrap();
            Settlement {
                call_id: format!("c-{tool_use_id}"),
                event: Event::PreToolUse,
                payload: payload.into(),
                action: String::new(),
                stderr: String::new(),
                exit: 0,
                denied: true,
                at: 1_796_504_400.0,
                after: Vec::new(),
                friction: Tally {
                    rung: Some("hub-cost".into()),
                    seat: Some(seat.into()),
                    prefix: "bypass:".into(),
                    ..Tally::default()
                },
                reads: None,
                chat_name: Some(seat.into()),
                chat_dir: None,
                canonical: None,
                held_notes: Vec::new(),
            }
        };

        // Synthetic probe variants (release_follower.rs & scripts/hook-decision-probe): none may write friction rows.
        for s in [
            make("hook-decision-probe", "hook-decision-probe", "toolu_probe_deny"),
            make("custom-probe-seat", "other-session", "toolu_probe_deny"),
            make("custom-probe-seat", "hook-decision-probe", "toolu_other"),
        ] {
            committed(&dir, &s, 240);
        }
        let ledger = dir.join(".state").join("friction.jsonl");
        assert!(
            !ledger.exists(),
            "synthetic hook-decision-probe calls must not record friction rows; got: {:?}",
            fs::read_to_string(&ledger).ok()
        );

        // Real seat refusal still records as expected.
        committed(&dir, &make("fleet-demojc", "real-session", "toolu_real_1"), 240);
        let raw = fs::read_to_string(&ledger).expect("real seat refusal must write friction.jsonl");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 1, "expected exactly 1 row for real seat: {raw}");
        let row: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(row["seat"], serde_json::json!("fleet-demojc"));
        assert_eq!(row["facts"]["tool_use_id"], serde_json::json!("toolu_real_1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_day_does_not_block_on_fifo() {
        let dir = fresh_dir("fifo");
        let fifo = dir.join("friction.jsonl");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(first_day(&fifo_clone));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(got) => {
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                assert!(got.is_none(), "first_day must reject FIFO");
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("first_day blocked on FIFO");
            }
        }
    }
}
