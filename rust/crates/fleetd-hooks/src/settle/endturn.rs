//! The lines themselves are settings (`end_of_turn.hints`, shipped EMPTY): each entry is `id:template`, the id one
//! of the detectors below, the template the whole line with `{file}` `{symbol}` `{name}` `{dir}` `{count}` slots.
//! A detector with no configured line stays silent; a detector whose tool the turn already used stays silent.
//!
//! Data: `working-set.jsonl` rows since `counters.json`'s `turn-opened-at` (bounded tail read), the said-done rows
//! the Stop's own settlement staged, and the pending/last hint files. Everything is fail-open: any fault skips
//! the hint, never the turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use fleetd_infra::pyjson::{self, PyJson};

use super::record::Env;
use super::{atomic_write_no_sync, blocks, read, session_dir, stamp_of, Settlement};
use crate::effects::ValidatedEffect;
use crate::Event;

/// The settings key: a words list of `id:template` lines, shipped empty.
pub const KEY: &str = "end_of_turn.hints";
const PENDING: &str = "endturn-hint.json";
const LAST: &str = "endturn-last.json";
const COUNTERS: &str = "endturn-hints.json";
/// A pending hint older than this is stale: the turn it judged is long gone.
const FRESH_S: f64 = 3600.0;
/// Bounded tail of the working-set ring a Stop reads (the ring keeps 400 rows; the byte cap guards a fat row).
const RING_MAX: u64 = 512 * 1024;
const ROWS_MAX: usize = 400;
/// The file kinds a hint names (the edit_check spec's list, carried here for `{file}` picks).
const CODE_EXTS: &[&str] = &["rs", "ts", "tsx", "js", "jsx", "go", "py"];
/// Greps of one symbol at or past this count read as "the same symbol over and over".
const GREP_REPEAT: usize = 3;
/// Said-done text words that read as a causal claim ("the bug is", "root cause") with no run behind them.
const CLAIMS: &[&str] = &["bug", "cause", "root cause", "culprit", "regression", "broke", "broken"];

/// The `id:template` lines the setting carries, in order.
fn lines(settings: &BTreeMap<String, Value>) -> Vec<(String, String)> {
    settings
        .get(KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|entry| entry.split_once(':'))
        .map(|(id, template)| (id.trim().to_string(), template.trim().to_string()))
        .filter(|(id, template)| {
            !id.is_empty()
                && id.len() <= 24
                && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && !template.is_empty()
        })
        .collect()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn code_file(path: &str) -> bool {
    path.rsplit('.').next().is_some_and(|ext| CODE_EXTS.contains(&ext))
}

fn parent_dir(path: &str) -> String {
    Path::new(path).parent().map(|p| p.display().to_string()).unwrap_or_default()
}

/// One turn's facts, folded from its working-set rows.
#[derive(Default)]
struct Turn {
    /// (path, symbol) of each landed edit, in call order.
    edits: Vec<(String, String)>,
    /// The configured assistant call's `<sub> <verb>` spellings the turn ran (shell `v` rows and `mcp__<bin>__*`
    /// tool names), read through `assistant.command` — empty when the team names no assistant call.
    verbs: std::collections::BTreeSet<String>,
    /// Grep-tool symbol -> times seen.
    greps: BTreeMap<String, usize>,
    /// Programs whose own resolution failed (`bad` rows).
    bad: Vec<String>,
    /// A said-done row claimed a bug/cause with no `pa scan|xray|run` behind it.
    claims: bool,
}

fn row_strs(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// `assistant.command`'s words (binary first, then its subcommand path), lowercased for matching; empty names no
/// assistant call, so no spelling ever reads as one of its verbs.
fn assistant(settings: &BTreeMap<String, Value>) -> Vec<String> {
    settings
        .get("assistant.command")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|w| w.to_lowercase())
        .collect()
}

/// The `<verb>` a working-set spelling or MCP tool name carries for the configured assistant call; None when it
/// names no such call. A shell spelling opens `<bin> <sub...> <verb>`; an MCP tool is `mcp__<bin>__<sub>_<verb>`
/// (the sub path's words joined by `_`, each stripped once).
fn pa_verb(text: &str, assistant: &[String]) -> Option<String> {
    let (bin, tail) = assistant.split_first()?;
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.first().is_some_and(|w| w.rsplit('/').next() == Some(bin.as_str()))
        && words.len() > tail.len() + 1
        && tail.iter().enumerate().all(|(i, want)| words.get(i + 1) == Some(&want.as_str()))
    {
        return words.get(tail.len() + 1).map(|w| (*w).to_string()).filter(|w| !w.is_empty());
    }
    let prefix = format!("mcp__{bin}__");
    let rest = lower.strip_prefix(&prefix)?;
    let sub = tail.join("_");
    let verb = if sub.is_empty() { rest } else { rest.strip_prefix(&format!("{sub}_")).unwrap_or(rest) };
    (!verb.is_empty()).then(|| verb.to_string())
}

/// Fold the session's working-set rows at or after `opened` (epoch seconds) into a [`Turn`].
fn turn_rows(sd: &Path, opened: f64, assistant: &[String]) -> Turn {
    let mut turn = Turn::default();
    let Ok((bytes, cut)) = fleetd_infra::fs::read_no_follow(&sd.join("working-set.jsonl"), RING_MAX, true) else {
        return turn;
    };
    let slice: &[u8] = if cut {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => &bytes[nl + 1..],
            None => return turn,
        }
    } else {
        &bytes
    };
    let text = String::from_utf8_lossy(slice);
    for line in text.lines().take(ROWS_MAX) {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let ts = row.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        if ts < opened - 1.0 {
            continue;
        }
        let tool = row.get("t").and_then(Value::as_str).unwrap_or("");
        if let Some(verb) = pa_verb(tool, assistant) {
            turn.verbs.insert(verb);
        }
        for spell in row_strs(&row, "v") {
            if let Some(verb) = pa_verb(&spell, assistant) {
                turn.verbs.insert(verb);
            }
        }
        if tool == "Grep" {
            if let Some(sym) = row.get("sym").and_then(Value::as_str) {
                *turn.greps.entry(sym.to_string()).or_default() += 1;
            }
        }
        if row.get("e").and_then(Value::as_i64) == Some(1) {
            let sym = row.get("sym").and_then(Value::as_str).unwrap_or("").to_string();
            for path in row_strs(&row, "p") {
                turn.edits.push((path, sym.clone()));
            }
        }
        if row.get("ok").and_then(Value::as_i64) == Some(0) {
            if let Some(bad) = row.get("bad").and_then(Value::as_str) {
                if !turn.bad.iter().any(|b| b == bad) {
                    turn.bad.push(bad.to_string());
                }
            }
        }
    }
    turn
}

/// The said-done rows the Stop's settlement staged: did the seat claim a bug or a cause this turn?
fn said_claims(s: &Settlement) -> bool {
    s.after
        .iter()
        .filter(|e| e.op == "saiddone_record")
        .filter_map(|e| e.args.get("rows"))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .any(|row| {
            let lower = row.to_lowercase();
            CLAIMS.iter().any(|c| {
                if c.contains(' ') {
                    lower.contains(*c)
                } else {
                    lower.split(|ch: char| !ch.is_ascii_alphanumeric()).any(|w| w == *c)
                }
            })
        })
}

/// `{file}` `{symbol}` `{name}` `{dir}` `{count}` slots; an unknown or unfilled slot sinks the line (None).
fn render(template: &str, vars: &BTreeMap<&str, String>) -> Option<String> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let key = &after[..close];
        out.push_str(vars.get(key)?.as_str());
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// One detector's pick: its settings id, the hinted assistant-call tool, and the `{...}` slot values it renders.
struct Pick {
    id: &'static str,
    tool: &'static str,
    vars: BTreeMap<&'static str, String>,
}

fn pick(turn: &Turn, lines: &[(String, String)]) -> Option<Pick> {
    let silent = |used: &[&str]| turn.verbs.iter().any(|v| used.contains(&v.as_str()));
    let code_edits: Vec<&(String, String)> = turn.edits.iter().filter(|(p, _)| code_file(p)).collect();
    let first_code = code_edits.first();
    // 1. `check`: a code file changed and nothing checked it this turn.
    if let Some((file, sym)) = first_code {
        if !silent(&["check"]) && lines.iter().any(|(id, _)| id == "check") {
            let mut vars = BTreeMap::new();
            vars.insert("file", file.clone());
            vars.insert("dir", parent_dir(file));
            if !sym.is_empty() {
                vars.insert("symbol", sym.clone());
            }
            return Some(Pick { id: "check", tool: "check", vars });
        }
    }
    // 2. `refs`: a symbol landed in an edit and no reference tool ran.
    if let Some((file, sym)) = turn.edits.iter().find(|(_, sym)| !sym.is_empty()) {
        if !silent(&["refs", "def", "call_hierarchy", "pa_trace", "nav", "trace"]) && lines.iter().any(|(id, _)| id == "refs") {
            let mut vars = BTreeMap::new();
            vars.insert("symbol", sym.clone());
            vars.insert("file", file.clone());
            vars.insert("dir", parent_dir(file));
            return Some(Pick { id: "refs", tool: "refs", vars });
        }
    }
    // 3. `scan`: the turn claimed a bug or a cause and no proving tool ran.
    if turn.claims
        && !silent(&["scan", "xray", "pa_run", "run", "pa_scan"])
        && lines.iter().any(|(id, _)| id == "scan")
    {
        if let Some((file, _)) = first_code.copied().or_else(|| turn.edits.first()) {
            let mut vars = BTreeMap::new();
            vars.insert("file", file.clone());
            vars.insert("dir", parent_dir(file));
            return Some(Pick { id: "scan", tool: "scan", vars });
        }
    }
    // 4. `def`: the same symbol grepped over and over, never asked of the index.
    if let Some((sym, count)) = turn.greps.iter().filter(|(_, n)| **n >= GREP_REPEAT).max_by_key(|(_, n)| *n) {
        if !silent(&["def", "refs", "grep", "nav", "pa_grep"]) && lines.iter().any(|(id, _)| id == "def") {
            let mut vars = BTreeMap::new();
            vars.insert("symbol", sym.clone());
            vars.insert("count", count.to_string());
            return Some(Pick { id: "def", tool: "def", vars });
        }
    }
    // 5. `seam`: a program failed to resolve and the seam was never asked.
    if let Some(name) = turn.bad.first() {
        if !silent(&["seam"]) && lines.iter().any(|(id, _)| id == "seam") {
            let mut vars = BTreeMap::new();
            vars.insert("name", name.clone());
            return Some(Pick { id: "seam", tool: "seam", vars });
        }
    }
    None
}

/// `endturn.at_stop`: fold the ended turn and stage its one hint line for the next prompt. Fail-open throughout.
pub fn at_stop(env: &Env<'_>, s: &Settlement) {
    if s.event != Event::Stop || blocks(&s.action, s.exit) || s.denied {
        return;
    }
    let lines = lines(env.settings);
    if lines.is_empty() {
        return;
    }
    let Some(sid) = s.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    if s.payload.contains_key("agent_id") {
        return;
    }
    let sd = session_dir(env.global_dir, sid);
    let opened = read(&sd.join("counters.json"))
        .map(|doc| stamp_of(doc.get("turn-opened-at")))
        .unwrap_or(0.0);
    if opened <= 0.0 {
        return;
    }
    let assistant_words = assistant(env.settings);
    let mut turn = turn_rows(&sd, opened, &assistant_words);
    turn.claims = said_claims(s);
    let Some(pick) = pick(&turn, &lines) else { return };
    let Some((_, template)) = lines.iter().find(|(id, _)| id.as_str() == pick.id) else { return };
    let Some(line) = render(template, &pick.vars) else { return };
    let doc = PyJson::obj([
        ("v", PyJson::int(1)),
        ("id", PyJson::Str(pick.id.to_string())),
        ("tool", PyJson::Str(pick.tool.to_string())),
        ("line", PyJson::Str(line)),
        ("at", PyJson::Float(now())),
    ]);
    let _ = atomic_write_no_sync(&sd.join(PENDING), format!("{}\n", pyjson::dumps(&doc)).as_bytes(), 0o600);
}

/// `endturn.deliver`: the next allowed UserPromptSubmit carries the pending line as a note and stages its spend.
/// Called from the UPS arm of the chain only when the verdict is Allow.
pub fn deliver(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    payload: &Map<String, Value>,
    notes: &mut Vec<String>,
    after: &mut Vec<ValidatedEffect>,
) {
    if lines(settings).is_empty() || payload.contains_key("agent_id") {
        return;
    }
    let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
    if crate::settle::prompt::bg_result(prompt) {
        return;
    }
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let path = session_dir(global_dir, sid).join(PENDING);
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return };
    let at = doc.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    if now() - at > FRESH_S {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let (Some(id), Some(line), Some(tool)) = (
        doc.get("id").and_then(Value::as_str),
        doc.get("line").and_then(Value::as_str),
        doc.get("tool").and_then(Value::as_str),
    ) else {
        return;
    };
    notes.push(line.to_string());
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "endturn_hint_spend",
        "args": {"session": sid, "id": id, "tool": tool},
    })) {
        after.push(effect);
    }
}

/// The spend sink's write: consume the pending file when it still names this hint, remember it as the session's
/// last shown hint (for follow counting), and count the showing.
pub fn spend(global_dir: &Path, session: &str, id: &str, tool: &str) {
    if session.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let pending = sd.join(PENDING);
    let mut consumed_tool = tool.to_string();
    if let Ok(raw) = fleetd_infra::fs::read_regular(&pending) {
        if let Ok(doc) = serde_json::from_slice::<Value>(&raw) {
            if doc.get("id").and_then(Value::as_str) == Some(id) {
                if let Some(t) = doc.get("tool").and_then(Value::as_str) {
                    consumed_tool = t.to_string();
                }
                let _ = std::fs::remove_file(&pending);
            }
        }
    }
    if !consumed_tool.is_empty() {
        let last = serde_json::json!({"v": 1, "id": id, "tool": consumed_tool, "at": now(), "followed": false});
        let _ = atomic_write_no_sync(&sd.join(LAST), format!("{last}").as_bytes(), 0o600);
    }
    bump(global_dir, "shown", id, 1);
}

/// A PostToolUse settlement: did the call run the hinted `<sub> <tool>` of the configured assistant call? Count
/// the follow once.
pub fn follow(env: &Env<'_>, payload: &Map<String, Value>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let sd = session_dir(env.global_dir, sid);
    let path = sd.join(LAST);
    if !path.exists() {
        return;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return };
    if doc.get("followed").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let (Some(id), Some(tool)) = (
        doc.get("id").and_then(Value::as_str),
        doc.get("tool").and_then(Value::as_str).filter(|t| !t.is_empty()),
    ) else {
        return;
    };
    let cmd = payload
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|tin| tin.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if cmd.is_empty() || !mentions_pa_tool(cmd, tool, &assistant(env.settings)) {
        return;
    }
    let mut next = doc.clone();
    if let Some(obj) = next.as_object_mut() {
        obj.insert("followed".into(), Value::Bool(true));
    }
    let _ = atomic_write_no_sync(&path, format!("{next}").as_bytes(), 0o600);
    bump(env.global_dir, "followed", id, 1);
}

/// The configured assistant call's `<bin> [sub...] <tool>` as words in the command line (a wrapped `bash -c '...'`
/// still spells it): the binary, then its subcommand path and the hinted tool within the next few words.
fn mentions_pa_tool(cmd: &str, tool: &str, assistant: &[String]) -> bool {
    let Some(bin) = assistant.first() else { return false };
    let lower = cmd.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().position(|w| *w == bin.as_str()).is_some_and(|at| {
        (at + 1..words.len().min(at + 9)).any(|j| {
            let tail = &assistant[1..];
            words[j..].len() > tail.len()
                && tail.iter().enumerate().all(|(i, want)| words.get(j + i) == Some(&want.as_str()))
                && words.get(j + tail.len()) == Some(&tool)
        })
    })
}

fn counters_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(COUNTERS)
}

fn bump(global_dir: &Path, field: &str, id: &str, by: i64) {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    let path = counters_path(global_dir);
    let mut doc: Value = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({"v": 1}));
    let obj = doc.as_object_mut().expect("filtered to an object");
    let bucket = obj.entry(field).or_insert_with(|| serde_json::json!({}));
    if let Some(map) = bucket.as_object_mut() {
        let cur = map.get(id).and_then(Value::as_i64).unwrap_or(0);
        map.insert(id.to_string(), Value::from(cur + by));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = atomic_write_no_sync(&path, format!("{doc}").as_bytes(), 0o600);
}

/// Test/inspection view of the follow counters (`{"shown": {...}, "followed": {...}}`).
pub fn counters(global_dir: &Path) -> Value {
    fleetd_infra::fs::read_regular(&counters_path(global_dir))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({"v": 1}))
}
