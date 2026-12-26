//! Lock order (strict, never reversed): `publish_state` or `ledger_lock` BEFORE `book`.
//! Zero fsyncs: snapshots and published books write via `fleetd_infra::fs::replace_unsynced`, and
//! native ledger rows append without sync.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions, StagedReplace};
use fleetd_infra::heap::HeapSize;
use fleetd_infra::pyjson::float_repr;
use serde::ser::{SerializeMap, SerializeSeq, Serializer as _};
use serde::Serialize;
use serde_json::{json, Map, Number, Value};

/// Separator between member shapes of a pipeline's composite key.
pub const PIPE: &str = " | ";
/// Between the members of a call priced as one: what a dear call of several commands is remembered by.
pub const CALL: &str = " ; ";
/// Legacy Python-owned ledger (`hubcost.LEDGER`), native Rust ledger, v2 book snapshot, and one-time seed.
pub const LEDGER: &str = "hub-cost.jsonl";
pub const NATIVE_LEDGER: &str = "hub-cost-native.jsonl";
pub const SNAPSHOT: &str = "hub-cost.book.json";
pub const SEED: &str = "hub-cost.seed.jsonl";
/// The snapshot's key for per-family cells, which no shape text can be (`hubcost.PROGRAMS`).
pub const PROGRAMS: &str = "\0programs";
/// The prefix of a shape's node cells (`hubcost.NODE`).
pub const NODE: &str = "n:";

/// A cell's twelve numbers (`hubcost.N_H ... E_R`).
pub const N_H: usize = 0;
pub const H: usize = 1;
pub const N_L: usize = 2;
pub const L: usize = 3;
pub const T_H: usize = 4;
pub const T_L: usize = 5;
pub const V_H: usize = 6;
pub const V_L: usize = 7;
pub const E_H: usize = 8;
pub const SEEN: usize = 9;
pub const E_W: usize = 10;
pub const E_R: usize = 11;
pub const WIDTH: usize = 12;
pub type Cell = [f64; WIDTH];

pub const PUBLISH_BATCH: usize = 50;

/// The native ledger's writer lock wait (gate-2 memory): `hub-cost-native.jsonl.lock`, the same `LockGuard` convention
/// the said-done ledger takes, taken by every [`append_native_row`] and by the compaction-time trim, so a rewrite
/// never races an append.
const NATIVE_LOCK_WAIT: Duration = Duration::from_secs(5);
const NATIVE_LOCK_STEP: Duration = Duration::from_millis(5);

/// Minimum base `hub-cost-book.json` size before using the append-only delta sidecar.
const BOOK_DELTA_MIN_BASE_BYTES: u64 = 16 * 1024;
/// Compact `hub-cost-book.delta.jsonl` back into `hub-cost-book.json` once the sidecar reaches 2 MiB.
const BOOK_DELTA_COMPACT_BYTES: u64 = 2 * 1024 * 1024;
/// Compact `hub-cost-book.delta.jsonl` back into `hub-cost-book.json` after 24 half-TTL checkpoints (24 * 150s = 1h).
const BOOK_DELTA_COMPACT_LINES: usize = 24;
/// Compact `hub-cost-book.delta.jsonl` back into `hub-cost-book.json` after 1 hour since the base snapshot.
const BOOK_DELTA_COMPACT_AGE_S: f64 = 3600.0;
/// Steady-state compaction headroom divisor (10% above `book_max_shapes`) after at least one compaction so a full
/// book does not rewrite `hub-cost.book.json` on every single new shape while still bounding growth tightly.
const BOOK_OVER_CAP_SLACK_DIVISOR: usize = 10;
pub const MAX_REPO_CELLS_PER_SHAPE: usize = 32;
/// Backstop age (seconds) past which any orphaned `StagedReplace` `.tmp` file beside the book is unlinked even if its
/// PID was recycled by another process (dead-PID `.tmp` files are unlinked immediately).
const STALE_TMP_AGE_S: u64 = 3600;

pub(crate) fn book_delta_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hub-cost-book.json");
    let delta_name = match name.strip_suffix(".json") {
        Some(stem) => format!("{stem}.delta.jsonl"),
        None => format!("{name}.delta.jsonl"),
    };
    path.with_file_name(delta_name)
}

#[derive(Serialize)]
struct BookDeltaLine<'a> {
    v: i64,
    base_ino: u64,
    base_size: u64,
    base_at: f64,
    published_at: f64,
    ttl_s: f64,
    rows: &'a Map<String, Value>,
    programs: &'a Map<String, Value>,
}

/// Replay matching append-only delta lines from `delta_path` onto a decoded v1 published book `doc`.
/// Lines whose `(v, base_ino, base_size, base_at)` do not match the base snapshot, or a torn trailing
/// line without a terminating newline, stop replay safely without failing the read.
pub(crate) fn replay_book_delta(
    doc: &mut Value,
    base_sig: fleetd_infra::tail::StatKey,
    delta_path: &Path,
) {
    let Ok(buf) = read_regular(delta_path) else {
        return;
    };
    if buf.is_empty() {
        return;
    }
    let Some(base_at) = doc.get("published_at").and_then(Value::as_f64) else {
        return;
    };
    for line in buf.split_inclusive(|&b| b == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        let Ok(Value::Object(mut delta)) = serde_json::from_slice::<Value>(line) else {
            break;
        };
        if delta.get("v").and_then(Value::as_i64) != Some(crate::hubcost::BOOK_VERSION) {
            break;
        }
        if delta.get("base_ino").and_then(Value::as_u64) != Some(base_sig.ino)
            || delta.get("base_size").and_then(Value::as_u64) != Some(base_sig.size)
        {
            break;
        }
        let Some(delta_base_at) = delta.get("base_at").and_then(Value::as_f64) else {
            break;
        };
        if (delta_base_at - base_at).abs() > 1e-3 {
            break;
        }
        let Some(obj) = doc.as_object_mut() else {
            break;
        };
        if let Some(pub_at) = delta.get("published_at").and_then(Value::as_f64).filter(|v| v.is_finite()) {
            obj.insert("published_at".to_owned(), finite_json(pub_at));
        }
        if let Some(ttl_s) = delta.get("ttl_s").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0) {
            obj.insert("ttl_s".to_owned(), finite_json(ttl_s));
        }
        if let Some(Value::Object(delta_rows)) = delta.remove("rows") {
            let rows_entry = obj.entry("rows".to_owned()).or_insert_with(|| Value::Object(Map::new()));
            if !rows_entry.is_object() {
                *rows_entry = Value::Object(Map::new());
            }
            if let Some(rows_map) = rows_entry.as_object_mut() {
                for (k, v) in delta_rows {
                    if v.is_null() {
                        rows_map.remove(&k);
                    } else if v.is_object() {
                        rows_map.insert(k, v);
                    }
                }
            }
        }
        if let Some(Value::Object(delta_progs)) = delta.remove("programs") {
            let progs_entry = obj.entry("programs".to_owned()).or_insert_with(|| Value::Object(Map::new()));
            if !progs_entry.is_object() {
                *progs_entry = Value::Object(Map::new());
            }
            if let Some(progs_map) = progs_entry.as_object_mut() {
                for (k, v) in delta_progs {
                    if v.is_null() {
                        progs_map.remove(&k);
                    } else if v.is_array() {
                        progs_map.insert(k, v);
                    }
                }
            }
        }
    }
}

pub fn family(shape: &str) -> String {
    if shape.contains(PIPE) || shape.contains(CALL) {
        return shape.to_string();
    }
    if shape.starts_with("python -m ") {
        return shape.splitn(4, ' ').take(3).collect::<Vec<_>>().join(" ");
    }
    if shape.starts_with("ls @directory")
        || shape.starts_with("ls @recursive")
        || shape.starts_with("ls @unknown")
    {
        return shape.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" ");
    }
    shape.split(' ').next().unwrap_or("").to_string()
}

/// Whether a charged shape is a job sent to a node and not waited for, alone or read by plain filters.
fn detached_send(shape: &str) -> bool {
    const FILTERS: &[&str] = &["cat", "cut", "grep", "head", "sed", "sort", "tail", "tee", "tr", "wc"];
    let mut members = shape.split(PIPE).map(|m| m.split(' '));
    let sends = members.next().is_some_and(|mut m| m.next() == Some("fab") && m.any(|w| w == "--detach"));
    sends && members.all(|mut m| m.next().is_some_and(|program| FILTERS.contains(&program)))
}

/// The fold's thresholds and compaction limits (`hubcost.Conf`).
#[derive(Clone, Debug)]
pub struct BookConf {
    pub heavy_cpu_s: f64,
    pub background_wall_s: f64,
    pub rate_cores: f64,
    pub light_runs: f64,
    pub share: f64,
    pub fade: f64,
    pub cost_fade: f64,
    pub ledger_max_bytes: u64,
    pub book_max_shapes: usize,
    pub fab_cost_journal: String,
    pub hub_core_speed: f64,
    pub launchers: Vec<String>,
    pub shape_words: usize,
    /// `hub_cost.command_groups`: programs (or program-verb pairs) whose next word is the command, kept in the shape.
    pub command_groups: Vec<String>,
    /// `hub_cost.named_paths_max`: the most files a git call may name and still be priced apart from the whole tree.
    pub named_paths_max: usize,
    pub tree_bucket_doublings: u32,
    pub stale_s: f64,
    /// Max per-shape `r:<repo>` (and `n:r:<repo>`) cells kept during compaction; 0 disables per-shape repo cap.
    pub max_repo_cells: usize,
}

impl Default for BookConf {
    fn default() -> Self {
        Self::from_settings(&BTreeMap::new())
    }
}

impl BookConf {
    /// Read fold thresholds, node-cost scaling, grammar, and compaction limits from effective settings + shipped catalog defaults.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let num = |key: &str, fallback: f64| {
            crate::hubcost::setting(settings, key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(fallback)
        };
        let int = |key: &str, fallback: i64| {
            crate::hubcost::setting(settings, key)
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
                .unwrap_or(fallback)
        };
        let runs = |key: &str, fallback: i64| 1.0 - 1.0 / int(key, fallback).max(1) as f64;
        let fab_cost_journal = crate::hubcost::setting(settings, "hub_cost.fab_cost_journal")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let hub_core_speed = num("hub_cost.hub_core_speed", 0.45).clamp(0.01, 100.0);
        let launchers = crate::hubcost::setting(settings, "hub_cost.launchers")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_else(|| {
                [
                    "npx", "bunx", "pnpm exec", "pnpm dlx", "npm exec", "yarn exec", "yarn dlx",
                    "uv run", "poetry run", "pipx run",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect()
            });
        let command_groups = crate::hubcost::setting(settings, "hub_cost.command_groups")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        Self {
            heavy_cpu_s: num("hub_cost.heavy_cpu_s", 180.0),
            background_wall_s: num("hub_cost.background_wall_s", 30.0),
            rate_cores: num("hub_cost.rate_cores", 1.0),
            light_runs: num("hub_cost.light_runs", 1.0),
            share: num("hub_cost.heavy_share", 0.5),
            fade: runs("hub_cost.memory_runs", 20),
            cost_fade: runs("hub_cost.cost_memory_runs", 4),
            ledger_max_bytes: int("hub_cost.ledger_max_bytes", 4 << 20).max(0) as u64,
            book_max_shapes: int("hub_cost.book_max_shapes", 50_000).max(0) as usize,
            fab_cost_journal,
            hub_core_speed,
            launchers,
            shape_words: int("hub_cost.shape_words", 1).clamp(0, 4) as usize,
            command_groups,
            named_paths_max: int("hub_cost.named_paths_max", 9).max(0) as usize,
            tree_bucket_doublings: int("hub_cost.tree_bucket_doublings", 1).clamp(1, 8) as u32,
            stale_s: num("hub_cost.stale_s", 604_800.0).max(0.0),
            max_repo_cells: MAX_REPO_CELLS_PER_SHAPE,
        }
    }
}

pub fn node_cpu(event: &Value, conf: &BookConf) -> Option<f64> {
    let cpu = event.get("cpu_s").and_then(Value::as_f64).filter(|v| v.is_finite())?;
    let speed = event
        .get("core_speed")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    Some(cpu * speed / conf.hub_core_speed.max(1e-6))
}

const FREE_BUILTINS: &[&str] = &[
    "cd", "pushd", "popd", "dirs", "echo", "printf", "export", "set", "unset", "declare", "typeset",
    "local", "readonly", "read", "test", "[", "[[", "true", "false", ":", "shift", "return", "exit",
    "wait", "type", "hash", "alias", "unalias", "umask", "ulimit", "let", "getopts", "shopt", "jobs",
    "times", "break", "continue", "disown", "help", "history", "mapfile", "readarray", "caller",
];

const SHELL_NAMES: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];
const SHAPE_EXTRA: usize = 3;

fn is_bare_word(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else { return false };
    first.is_ascii_alphabetic()
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'+' | b'-'))
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_python_prog(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("python") else { return false };
    if rest.is_empty() {
        return true;
    }
    let Some(tail) = rest.strip_prefix('2').or_else(|| rest.strip_prefix('3')) else {
        return false;
    };
    if tail.is_empty() {
        return true;
    }
    tail.strip_prefix('.').is_some_and(is_ascii_digits)
}

fn magnitude(digits: &str) -> usize {
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() { 1 } else { trimmed.len() }
}

fn shape_word(text: &str) -> String {
    if is_bare_word(text) {
        return text.to_owned();
    }
    if text.chars().any(crate::shellread::is_py_space) {
        return format!("#{:06x}", crate::hubcost::adopt::crc32_utf8(text) & 0x00FF_FFFF);
    }
    if is_ascii_digits(text) {
        return format!("~{}", magnitude(text));
    }
    if text.contains('/') {
        let tail = text.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        return if tail.is_empty() { "_".to_owned() } else { tail.to_owned() };
    }
    if text.contains('.') {
        let stripped: String = text.chars().filter(|&c| c != '.').collect();
        if !is_ascii_digits(&stripped) {
            return text.to_owned();
        }
    }
    "_".to_owned()
}

fn cost_token(text: &str) -> Option<String> {
    if let Some((k, v)) = text.split_once('=') {
        let kb = k.as_bytes();
        if !kb.is_empty()
            && (kb[0].is_ascii_alphabetic() || kb[0] == b'_')
            && kb[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && is_ascii_digits(v)
        {
            return Some(format!("{k}=~{}", magnitude(v)));
        }
    }
    if let Some(v) = text.strip_prefix("-j").or_else(|| text.strip_prefix("--jobs=")) {
        if is_ascii_digits(v) {
            return Some(format!("-j~{}", magnitude(v)));
        }
    }
    None
}

fn ls_mode(words: &[crate::shellread::Word]) -> &'static str {
    const VALUES: &[&str] = &[
        "-I", "--ignore", "--hide", "--quoting-style", "--sort", "--format", "--time",
        "--time-style", "--width", "--tabsize", "-w", "-T",
    ];
    let mut mode = "@directory";
    let mut i = 0;
    while i < words.len() {
        let w = &words[i];
        let text = w.text.as_str();
        if w.dynamic || w.split || w.glob {
            return "@unknown";
        }
        if text == "--" {
            break;
        }
        if VALUES.contains(&text) {
            i += 2;
            continue;
        }
        if text.starts_with("--") {
            if text.len() > 3 && "--recursive".starts_with(text) {
                mode = "@recursive";
            }
        } else if let Some(rest) = text.strip_prefix('-') {
            let chars: Vec<char> = rest.chars().collect();
            for (idx, &ch) in chars.iter().enumerate() {
                if matches!(ch, 'I' | 'w' | 'T') {
                    if idx + 1 == chars.len() {
                        i += 1;
                    }
                    break;
                }
                if ch == 'R' {
                    mode = "@recursive";
                }
            }
        }
        i += 1;
    }
    mode
}

/// Where git's verb stands past git's own options, the program at `at` (rules/hub_cost.ts gitVerbAt).
fn git_verb_at(words: &[crate::shellread::Word], at: usize) -> usize {
    const VALUED: &[&str] = &[
        "-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source",
    ];
    let mut i = at + 1;
    while let Some(w) = words.get(i) {
        if w.dynamic || !w.text.starts_with('-') || w.text == "--help" || w.text == "--" {
            break;
        }
        i += if VALUED.contains(&w.text.as_str()) { 2 } else { 1 };
    }
    i.min(words.len())
}

/// Whether a path names one file by its looks: a dot inside its last part, and nothing that spreads (a folder, a glob,
/// git's `:` magic).
fn names_a_file(path: &str) -> bool {
    let last = path.rsplit('/').next().unwrap_or("");
    !path.starts_with(':') && !path.contains(['*', '?', '[']) && last.find('.').is_some_and(|at| at > 0)
}

/// Whether the git call whose verb stands at `at` works on a few named files only (rules/hub_cost.ts fewNamedPaths).
fn few_named_paths(words: &[crate::shellread::Word], at: usize, most: usize) -> bool {
    let Some(verb) = words.get(at).filter(|w| !w.dynamic).map(|w| w.text.as_str()) else { return false };
    if !matches!(verb, "add" | "checkout" | "diff" | "log" | "restore") {
        return false;
    }
    let args = &words[at + 1..];
    if args.iter().any(|w| w.dynamic || w.glob || w.split || w.text.starts_with("--pathspec-from-file")) {
        return false;
    }
    let names: Vec<&str> = if let Some(dash) = args.iter().position(|w| w.text == "--") {
        args[dash + 1..].iter().map(|w| w.text.as_str()).collect()
    } else if matches!(verb, "add" | "restore")
        || (verb == "checkout" && args.iter().any(|w| w.text == "--theirs" || w.text == "--ours"))
    {
        args.iter().map(|w| w.text.as_str()).filter(|t| !t.starts_with('-')).collect()
    } else {
        return false;
    };
    !names.is_empty() && names.len() <= most && names.iter().all(|t| names_a_file(t))
}

fn shape_command(cmd: &crate::shellread::Command, conf: &BookConf) -> Option<String> {
    let words = &cmd.words;
    if words.is_empty() || words[0].dynamic || FREE_BUILTINS.contains(&cmd.program()) {
        return None;
    }
    let mut spelled = cmd.program().to_owned();
    let mut at = 0usize;
    for _ in 0..3 {
        let nxt = words
            .get(at + 1)
            .filter(|w| !w.dynamic)
            .map(|w| w.text.as_str())
            .unwrap_or("");
        let mut j = if conf.launchers.iter().any(|l| l == &spelled) {
            at + 1
        } else if !nxt.is_empty() {
            let pair = format!("{spelled} {nxt}");
            if conf.launchers.iter().any(|l| l == &pair) {
                at + 2
            } else {
                break;
            }
        } else {
            break;
        };
        while j < words.len() && words[j].text.starts_with('-') && !words[j].dynamic {
            j += 1;
        }
        if j >= words.len() || words[j].dynamic {
            return None;
        }
        spelled = words[j].text.rsplit('/').next().unwrap_or(&words[j].text).to_owned();
        at = j;
    }
    if SHELL_NAMES.contains(&spelled.as_str())
        && words
            .get(at + 1..words.len().min(at + 4))
            .unwrap_or(&[])
            .iter()
            .any(|w| w.text.starts_with('-') && !w.text.starts_with("--") && w.text[1..].contains('c'))
    {
        return None;
    }
    let python = is_python_prog(&spelled);
    if python {
        spelled = "python".to_owned();
    }
    let mut parts = if spelled == "ls" {
        vec![spelled, ls_mode(&words[at + 1..]).to_owned()]
    } else {
        vec![spelled]
    };
    let mut want = conf.shape_words;
    let mut kept = 0usize;
    let mut extra = 0usize;
    let mut i = if parts[0] == "git" { git_verb_at(words, at) } else { at + 1 };
    // hub_cost.command_groups, as rules/hub_cost.ts nativeShape: a group's subcommands are priced apart.
    let mut named = parts[0].clone();
    if !python && conf.command_groups.contains(&named) {
        want = want.max(1);
    }
    let plain = want;
    let fab = parts[0] == "fab";
    let mut dashed = false;
    while i < words.len() && (kept < want || extra < SHAPE_EXTRA) {
        let w = &words[i];
        let t = w.text.as_str();
        if w.dynamic {
            if python && kept == 0 && parts.len() == 1 {
                let tail = t.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                if !tail.is_empty() && !tail.contains('$') && !tail.contains('`') {
                    parts.push(shape_word(tail));
                }
            }
            break;
        }
        if t == "--" {
            if fab {
                break; // The words behind it are the node's, and price nothing here.
            }
            dashed = true;
            i += 1;
            continue;
        }
        // `--help` before `--` (and never after `python -c <code>`) prints and exits: its own shape, never priced by
        // the work the command does without it (rules/hub_cost.ts). Same for documented `<group> <tool> help` (sole
        // trailing word with no intervening flags) and a `fab` call that sends and does not wait.
        let is_group_tool_help = !dashed && !python && kept > plain && kept == want && t == "help" && i == at + 1 + kept && i + 1 == words.len();
        let tok = if !dashed && (t == "--help" || (fab && t == "--detach") || is_group_tool_help) {
            Some(t.to_owned())
        } else {
            cost_token(t)
        };
        if let Some(tok) = tok {
            if extra < SHAPE_EXTRA {
                parts.push(tok);
                extra += 1;
            }
            i += 1;
        } else if kept >= want {
            i += 1;
        } else if python && t == "-m" && i + 1 < words.len() && parts.len() == 1 {
            parts.push(format!("-m {}", words[i + 1].text));
            i += 2;
        } else if python && t == "-c" && i + 1 < words.len() && parts.len() == 1 {
            let mut body = words[i + 1].text.clone();
            body.push(' ');
            parts.push(shape_word(&body));
            kept += 1;
            i += 2;
            dashed = true;
        } else if t.starts_with('-') || t.contains('=') {
            i += 1;
        } else if is_ascii_digits(t) {
            if extra < SHAPE_EXTRA {
                parts.push(shape_word(t));
                extra += 1;
            }
            i += 1;
        } else {
            // A word only a group keeps names the thing asked for: an id says nothing as "_", so it stays as its hash.
            let said = shape_word(t);
            parts.push(if kept >= plain && said == "_" { shape_word(&format!("{t} ")) } else { said });
            kept += 1;
            i += 1;
            named.push(' ');
            named.push_str(t);
            if !python && kept >= want && conf.command_groups.contains(&named) {
                want = kept + 1;
            }
        }
    }
    if kept < want {
        if let Some((body, _)) = &cmd.stdin_body {
            let mut with_space = body.clone();
            with_space.push(' ');
            parts.push(format!("<<{}", shape_word(&with_space)));
        }
    }
    if parts[0] == "git" && few_named_paths(words, git_verb_at(words, at), conf.named_paths_max) {
        parts.push("@paths".to_owned());
    }
    Some(parts.join(" "))
}

fn shlex_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
    }
    if arg.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    }) {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

fn tree_bucket(files: u64, doublings: u32) -> String {
    let bits = u64::BITS - files.leading_zeros();
    (bits / doublings.max(1)).to_string()
}

pub fn node_keys(event: &Value, conf: &BookConf) -> Vec<Key> {
    let Some(argv) = event.get("argv").and_then(Value::as_array) else {
        return Vec::new();
    };
    if argv.is_empty() {
        return Vec::new();
    }
    let Some(words) = argv.iter().map(Value::as_str).collect::<Option<Vec<&str>>>() else {
        return Vec::new();
    };
    let text = words.into_iter().map(shlex_quote).collect::<Vec<_>>().join(" ");
    let files = event
        .get("files")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
        })
        .unwrap_or(0);
    let bucket = tree_bucket(files, conf.tree_bucket_doublings);
    let repo = event
        .get("tree_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Ok(parsed) = crate::shellread::read_with_config(
        &text,
        None,
        &BTreeMap::new(),
        crate::shellread::ShellReadConfig::default(),
    ) else {
        return Vec::new();
    };
    let mut out: Vec<Key> = Vec::new();
    for cmd in &parsed.commands {
        if cmd.origin == "remote" {
            continue;
        }
        if let Some(spelled) = shape_command(cmd, conf) {
            let key = Key { text: spelled, bucket: bucket.clone(), repo: repo.clone() };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

/// Whether a call's CPU measurement counts as heavy (`hubcost._cpu_heavy`).
pub fn cpu_heavy(cpu: f64, wall: Option<f64>, conf: &BookConf, rate: Option<f64>) -> bool {
    match wall {
        Some(w) if w >= conf.background_wall_s => rate.unwrap_or(cpu / w) >= conf.rate_cores,
        _ => cpu >= conf.heavy_cpu_s,
    }
}

/// Whether a cell has proven light (`hubcost._light`), sparing it from shared heavy blame. An average price is heavy only
/// beside half a dear run of its own (rules/hub_cost.ts cellHeavy): calls that were not dear can average to one that is.
pub fn light(cell: &Cell, n: usize, credit: usize, conf: &BookConf) -> bool {
    cell[n] >= conf.light_runs
        && cell[credit] < conf.share * cell[n]
        && (credit != H || cell[H] < conf.share || !cpu_heavy(cell[E_H], Some(cell[E_W]), conf, Some(cell[E_R])))
}

/// Whether a cell carries heavy, long, or rate evidence worth publishing (`hubcost._cell_notable`).
pub fn cell_notable(cell: &Cell) -> bool {
    cell[H] > 0.0 || cell[L] > 0.0 || cell[E_H] >= 1.0 || cell[E_R] >= 0.01
}

/// Python's `round(x, digits)`: decimal rounding with ties to even.
pub fn py_round(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.digits$}").parse().unwrap_or(x)
}

fn clean_finite(x: f64) -> f64 {
    if x.is_finite() {
        if x == 0.0 { 0.0 } else { x }
    } else {
        0.0
    }
}

fn finite_json(x: f64) -> Value {
    Number::from_f64(clean_finite(x)).map_or_else(|| json!(0.0), Value::Number)
}

fn cell_json(cell: &[f64], digits: Option<usize>) -> Value {
    Value::Array(
        cell.iter()
            .map(|&x| finite_json(digits.map_or(x, |d| py_round(x, d))))
            .collect(),
    )
}

struct CountingWriter<W> {
    inner: W,
    written: usize,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn json_io(err: serde_json::Error) -> io::Error {
    io::Error::other(err.to_string())
}

struct CellJson<'a> {
    slice: &'a [f64],
    digits: Option<usize>,
}

impl Serialize for CellJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.slice.len()))?;
        for &x in self.slice {
            let v = clean_finite(self.digits.map_or(x, |d| py_round(x, d)));
            seq.serialize_element(&v)?;
        }
        seq.end()
    }
}

struct ShapeCellsJson<'a> {
    shape: &'a Shape,
    len: usize,
    digits: Option<usize>,
}

impl Serialize for ShapeCellsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.shape.cells.len()))?;
        for (k, c) in &self.shape.cells {
            map.serialize_entry(k, &CellJson { slice: &c[..self.len], digits: self.digits })?;
        }
        map.end()
    }
}

struct ShapeRatesJson<'a>(&'a Shape);

impl Serialize for ShapeRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (k, c) in &self.0.cells {
            if c[E_W] != 0.0 || c[E_R] != 0.0 {
                map.serialize_entry(k, &CellJson { slice: &c[E_W..], digits: None })?;
            }
        }
        map.end()
    }
}

struct ProgramsCellsJson<'a>(&'a HashMap<Arc<str>, Cell>);

impl Serialize for ProgramsCellsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (fam, cell) in self.0 {
            map.serialize_entry(&**fam, &CellJson { slice: &cell[..10], digits: Some(4) })?;
        }
        map.end()
    }
}

struct ProgramsRatesJson<'a>(&'a HashMap<Arc<str>, Cell>);

impl Serialize for ProgramsRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (fam, cell) in self.0 {
            if cell[E_W] != 0.0 || cell[E_R] != 0.0 {
                map.serialize_entry(&**fam, &CellJson { slice: &cell[E_W..], digits: None })?;
            }
        }
        map.end()
    }
}

struct SnapshotRowsJson<'a> {
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotRowsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1 + self.ordered.len()))?;
        map.serialize_entry(PROGRAMS, &ProgramsCellsJson(self.programs))?;
        for &(name, shape) in self.ordered {
            map.serialize_entry(&**name, &ShapeCellsJson { shape, len: 10, digits: Some(4) })?;
        }
        map.end()
    }
}

struct SnapshotRatesJson<'a> {
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1 + self.ordered.len()))?;
        map.serialize_entry(PROGRAMS, &ProgramsRatesJson(self.programs))?;
        for &(name, shape) in self.ordered {
            map.serialize_entry(&**name, &ShapeRatesJson(shape))?;
        }
        map.end()
    }
}

struct SnapshotV2Json<'a> {
    t: f64,
    cursor: &'a Value,
    seeded: bool,
    ledger_ino: Option<u64>,
    native_offset: u64,
    native_ino: Option<u64>,
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotV2Json<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(9))?;
        map.serialize_entry("v", &2u8)?;
        map.serialize_entry("t", &clean_finite(self.t))?;
        map.serialize_entry("cursor", self.cursor)?;
        map.serialize_entry("seeded", &self.seeded)?;
        map.serialize_entry("ledger_ino", &self.ledger_ino)?;
        map.serialize_entry("native_offset", &self.native_offset)?;
        map.serialize_entry("native_ino", &self.native_ino)?;
        map.serialize_entry("rows", &SnapshotRowsJson { programs: self.programs, ordered: self.ordered })?;
        map.serialize_entry("rates", &SnapshotRatesJson { programs: self.programs, ordered: self.ordered })?;
        map.end()
    }
}

struct PublishStreamState<F> {
    lock_holds: usize,
    max_shapes_per_hold: usize,
    rows: usize,
    programs: usize,
    hook: F,
}

struct PublishedRowsStream<'a, F> {
    book: &'a RwLock<Book>,
    keys: &'a [Arc<str>],
    state: &'a RefCell<PublishStreamState<F>>,
}

impl<F: FnMut(PublishHook)> Serialize for PublishedRowsStream<'_, F> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (batch_idx, chunk) in self.keys.chunks(PUBLISH_BATCH).enumerate() {
            let batch: Vec<(Arc<str>, Option<Shape>)> = {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                let mut st = self.state.borrow_mut();
                st.lock_holds += 1;
                st.max_shapes_per_hold = st.max_shapes_per_hold.max(chunk.len());
                chunk.iter().map(|t| (Arc::clone(t), b.shapes.get(t).cloned())).collect()
            };
            for (name, shape_opt) in batch {
                if let Some(shape) = shape_opt.as_ref().filter(|s| s.published()) {
                    map.serialize_entry(&*name, &ShapeCellsJson { shape, len: WIDTH, digits: Some(4) })?;
                    self.state.borrow_mut().rows += 1;
                }
            }
            (self.state.borrow_mut().hook)(PublishHook::AfterShapeBatch(batch_idx));
        }
        map.end()
    }
}

struct PublishedProgramsStream<'a, F> {
    book: &'a RwLock<Book>,
    keys: &'a [Arc<str>],
    state: &'a RefCell<PublishStreamState<F>>,
}

impl<F: FnMut(PublishHook)> Serialize for PublishedProgramsStream<'_, F> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (batch_idx, chunk) in self.keys.chunks(PUBLISH_BATCH).enumerate() {
            let batch: Vec<(Arc<str>, Option<Cell>)> = {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                let mut st = self.state.borrow_mut();
                st.lock_holds += 1;
                st.max_shapes_per_hold = st.max_shapes_per_hold.max(chunk.len());
                chunk.iter().map(|f| (Arc::clone(f), b.programs.get(f).copied())).collect()
            };
            for (fam, cell_opt) in batch {
                if let Some(cell) = cell_opt.filter(cell_notable) {
                    map.serialize_entry(&*fam, &CellJson { slice: &cell, digits: Some(4) })?;
                    self.state.borrow_mut().programs += 1;
                }
            }
            (self.state.borrow_mut().hook)(PublishHook::AfterFamBatch(batch_idx));
        }
        map.end()
    }
}

/// One key of a ledger row (`hubcost._key`): shape text, bucket key (`str(b)`), optional repository.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub text: String,
    pub bucket: String,
    pub repo: Option<String>,
}

impl Key {
    pub fn parse(raw: &Value) -> Option<Self> {
        let arr = raw.as_array()?;
        if arr.len() < 2 {
            return None;
        }
        let text = arr[0].as_str()?.to_string();
        let bucket = match &arr[1] {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    i.to_string()
                } else if let Some(u) = n.as_u64() {
                    u.to_string()
                } else {
                    let f = n.as_f64()?;
                    if !f.is_finite() {
                        return None;
                    }
                    float_repr(f)
                }
            }
            Value::String(s) => s.clone(),
            _ => return None,
        };
        let repo = match arr.get(2) {
            Some(Value::String(s)) if arr.len() == 3 => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(_) if arr.len() != 3 => None,
            Some(_) => return None,
        };
        Some(Self { text, bucket, repo })
    }

    fn repo(&self) -> Option<&str> {
        self.repo.as_deref().filter(|r| !r.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Id {
    Own(Arc<str>, String),
    Fam(Arc<str>),
    Temp(usize),
}

/// One shape in the book: insertion sequence (tie-breaker for trim) and bucket cells.
#[derive(Clone, Debug)]
pub struct Shape {
    pub seq: u64,
    pub cells: Vec<(String, Cell)>,
}

impl Shape {
    /// One cell more, and room for no other: most of the 50,000 shapes have two cells, and a grown list holds four.
    fn add(&mut self, cell: (String, Cell)) {
        self.cells.reserve_exact(1);
        self.cells.push(cell);
    }
}

impl HeapSize for Shape {
    fn heap_bytes(&self) -> usize {
        self.cells.heap_bytes()
    }
}

impl Shape {
    /// Most recent `SEEN` timestamp across cells, or `0.0` if none.
    pub fn seen(&self) -> f64 {
        if self.cells.is_empty() {
            return 0.0;
        }
        self.cells.iter().map(|(_, c)| c[SEEN]).fold(f64::NEG_INFINITY, f64::max)
    }

    /// Whether the shape is published: has any node cell or notable cell.
    pub fn published(&self) -> bool {
        self.cells.iter().any(|(k, c)| k.starts_with(NODE) || cell_notable(c))
    }

    /// Whether either per-repo bucket class (`r:` or `n:r:`) exceeds `max_repo_cells`.
    fn repo_cells_over(&self, max_repo_cells: usize) -> bool {
        if max_repo_cells == 0 {
            return false;
        }
        let mut local = 0usize;
        let mut node = 0usize;
        for (k, _) in &self.cells {
            if k.starts_with("r:") {
                local += 1;
                if local > max_repo_cells {
                    return true;
                }
            } else if k.starts_with("n:r:") {
                node += 1;
                if node > max_repo_cells {
                    return true;
                }
            }
        }
        false
    }
}

/// Prune cells older than `stale_s` (`SEEN > 0`) and bound per-shape `r:` / `n:r:` cells to `max_repo_cells`
/// (keeping heavy/long cells and the most-recently-seen repositories). Returns the count of cells removed.
fn prune_shape_cells(shape: &mut Shape, now: f64, stale_s: f64, max_repo_cells: usize) -> usize {
    let before = shape.cells.len();
    if stale_s > 0.0 && now > 0.0 {
        shape.cells.retain(|(_, c)| !(c[SEEN] > 0.0 && now - c[SEEN] > stale_s));
    }
    if max_repo_cells > 0 {
        for prefix in ["r:", "n:r:"] {
            let mut idxs: Vec<usize> = shape
                .cells
                .iter()
                .enumerate()
                .filter_map(|(i, (k, _))| k.starts_with(prefix).then_some(i))
                .collect();
            if idxs.len() > max_repo_cells {
                // Keep active heavy/long cells first, then most-recently-seen repos.
                idxs.sort_by(|&a, &b| {
                    let ca = &shape.cells[a].1;
                    let cb = &shape.cells[b].1;
                    let ha = ca[H] > 0.0 || ca[L] > 0.0;
                    let hb = cb[H] > 0.0 || cb[L] > 0.0;
                    hb.cmp(&ha)
                        .then_with(|| cb[SEEN].total_cmp(&ca[SEEN]))
                        .then_with(|| shape.cells[a].0.cmp(&shape.cells[b].0))
                });
                let drop_set: HashSet<usize> = idxs.into_iter().skip(max_repo_cells).collect();
                let mut pos = 0usize;
                shape.cells.retain(|_| {
                    let keep = !drop_set.contains(&pos);
                    pos += 1;
                    keep
                });
            }
        }
    }
    before.saturating_sub(shape.cells.len())
}

pub(crate) fn prune_stale_staged_tmps(path: &Path) {
    let Some(target) = path.file_name().and_then(|n| n.to_str()) else { return };
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let Ok(files) = fleetd_infra::fs::regular_files(parent) else { return };
    let prefix = format!("{target}.");
    let self_pid = std::process::id();
    for file in files {
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(mid) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".tmp")) else { continue };
        let Some((pid_s, hex)) = mid.split_once('.') else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dead_pid = pid != self_pid && !Path::new(&format!("/proc/{pid}")).exists();
        let old_mtime = fs::symlink_metadata(&file)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() >= STALE_TMP_AGE_S);
        if dead_pid || old_mtime {
            let _ = fs::remove_file(&file);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tail {
    ino: Option<u64>,
    offset: u64,
}

fn read_from(path: &Path, offset: u64) -> io::Result<(u64, Vec<u8>)> {
    let mut f = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let ino = meta.ino();
    f.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    Ok((ino, data))
}

fn whole_lines(data: &[u8]) -> (impl Iterator<Item = &[u8]>, u64) {
    let end = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    (data[..end].split(|&b| b == b'\n').filter(|l| !l.is_empty()), end as u64)
}

use fleetd_infra::json::truthy;

fn number(v: Option<&Value>) -> Result<Option<f64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).map(Some).ok_or(()),
        Some(_) => Err(()),
    }
}

/// Whether `<root>/.state` holds a book snapshot, cost ledger, or one-time seed.
pub fn has_backing_files(root: &Path) -> bool {
    let dir = root.join(".state");
    dir.join(SNAPSHOT).is_file()
        || dir.join(LEDGER).is_file()
        || dir.join(NATIVE_LEDGER).is_file()
        || dir.join(SEED).is_file()
}

/// Build the published JSON object for one shape (`{ bucket: [12 rounded floats] }`), or `None` if quiet.
pub fn publish_entry_json(shape: &Shape) -> Option<Value> {
    if !shape.published() {
        return None;
    }
    Some(Value::Object(shape.cells.iter().map(|(k, c)| (k.clone(), cell_json(c, Some(4)))).collect()))
}

/// One `[shape, tree size bucket, tree]` a verdict asks the book about.
pub(crate) type Asked<'a> = (&'a str, i64, Option<&'a str>);

/// Adds to `rows` the cells of one shape that `rules/hub_cost.ts` `judgedBucket` reads for one key, here and on a
/// node (`n:`): the tree's own cell, else the cell of its size, else of the next smaller size, each only with a run
/// counted. `cells` are (bucket, published run count). The book has a cell for every tree and size it has seen, so
/// an answer of every cell grew with its age and passed the fact's cap; this one grows only with the keys asked.
pub(crate) fn add_judged(
    rows: &mut Map<String, Value>,
    (shape, b, tree): Asked<'_>,
    cells: &[(&str, f64)],
    cell: impl Fn(&str) -> Option<Value>,
) {
    let own = tree.filter(|t| !t.is_empty()).map(|t| format!("r:{t}"));
    let size = b.to_string();
    for on in ["", NODE] {
        let read = || cells.iter().filter(|(_, runs)| *runs > 0.0).filter_map(|(k, _)| Some((*k, k.strip_prefix(on)?)));
        let named = |want: &str| read().find(|(_, rest)| *rest == want).map(|(k, _)| k);
        let smaller = || {
            read()
                .filter_map(|(k, rest)| Some((rest.parse::<i64>().ok()?, k)))
                .filter(|(at, _)| *at < b)
                .max_by_key(|(at, _)| *at)
                .map(|(_, k)| k)
        };
        let Some(bucket) = own.as_deref().and_then(named).or_else(|| named(&size)).or_else(smaller) else { continue };
        let Some(value) = cell(bucket) else { continue };
        if let Value::Object(held) = rows.entry(shape).or_insert_with(|| Value::Object(Map::new())) {
            held.insert(bucket.to_owned(), value);
        }
    }
}

type KeySet = HashSet<Arc<str>>;

pub struct Book {
    root: PathBuf,
    pub shapes: HashMap<Arc<str>, Shape>,
    pub programs: HashMap<Arc<str>, Cell>,
    next_seq: u64,
    cursor: Value,
    seeded: bool,
    ledger: Tail,
    native: Tail,
    pending: u64,
    pub changed: bool,
    pub notable: bool,
    dirty_shapes: KeySet,
    dirty_fams: KeySet,
    folding: Option<(KeySet, KeySet)>,
    has_data: bool,
    max_shapes: usize,
    compacted_once: bool,
}

impl HeapSize for Book {
    fn heap_bytes(&self) -> usize {
        self.root
            .heap_bytes()
            .saturating_add(self.shapes.heap_bytes())
            .saturating_add(self.programs.heap_bytes())
            .saturating_add(self.cursor.heap_bytes())
            .saturating_add(self.dirty_shapes.heap_bytes())
            .saturating_add(self.dirty_fams.heap_bytes())
            .saturating_add(self.folding.heap_bytes())
    }
}

impl Book {
    /// Create an empty book rooted at `root`.
    pub fn empty(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            shapes: HashMap::new(),
            programs: HashMap::new(),
            next_seq: 0,
            cursor: Value::Null,
            seeded: false,
            ledger: Tail::default(),
            native: Tail::default(),
            pending: 0,
            changed: true,
            notable: false,
            dirty_shapes: HashSet::new(),
            dirty_fams: HashSet::new(),
            folding: None,
            has_data: false,
            max_shapes: 0,
            compacted_once: false,
        }
    }

    fn over_cap(&self, max_shapes: usize) -> bool {
        self.over_cap_with_repos(max_shapes, MAX_REPO_CELLS_PER_SHAPE)
    }

    fn over_cap_with_repos(&self, max_shapes: usize, max_repo_cells: usize) -> bool {
        if max_shapes > 0 {
            let limit = if self.compacted_once {
                max_shapes.saturating_add(max_shapes / BOOK_OVER_CAP_SLACK_DIVISOR)
            } else {
                max_shapes
            };
            if self.shapes.len() > limit || self.programs.len() > limit {
                return true;
            }
        }
        if max_repo_cells > 0 {
            let repo_limit = if self.compacted_once {
                max_repo_cells.saturating_mul(2)
            } else {
                max_repo_cells
            };
            if self.shapes.values().any(|s| s.repo_cells_over(repo_limit)) {
                return true;
            }
        }
        false
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join(".state")
    }

    pub fn shape_count(&self) -> usize {
        self.shapes.len()
    }

    pub fn program_count(&self) -> usize {
        self.programs.len()
    }

    pub fn has_backing_data(&self) -> bool {
        self.has_data || self.shape_count() > 0 || self.program_count() > 0 || has_backing_files(&self.root)
    }

    /// O(|keys| + |families|) lookup of published v1 entries directly from the live book
    /// (`py_round(x, 4)` cells, `shape.published()`, `cell_notable(cell)`): per key the cells [`add_judged`] picks.
    pub(crate) fn read_published_entries(
        &self,
        keys: &[Asked<'_>],
        families: &[&str],
    ) -> (Map<String, Value>, Map<String, Value>) {
        let mut rows = Map::new();
        for &key in keys {
            let Some(shape) = self.shapes.get(key.0).filter(|s| s.published()) else { continue };
            let cells: Vec<(&str, f64)> = shape.cells.iter().map(|(k, c)| (k.as_str(), if c[N_H] >= 1.0 { c[N_H] } else { py_round(c[N_H], 4) })).collect();
            add_judged(&mut rows, key, &cells, |bucket| {
                shape.cells.iter().find(|(k, _)| k == bucket).map(|(_, c)| cell_json(c, Some(4)))
            });
        }
        let mut programs = Map::new();
        for &fam in families {
            if programs.contains_key(fam) {
                continue;
            }
            if let Some(cell) = self.programs.get(fam).copied().filter(cell_notable) {
                programs.insert(fam.to_owned(), cell_json(&cell, Some(4)));
            }
        }
        (rows, programs)
    }

    /// Load snapshot (`hub-cost.book.json`), legacy ledger (`hub-cost.jsonl`), and native ledger
    /// (`hub-cost-native.jsonl`) past its snapshot offset.
    pub fn load(root: &Path, conf: &BookConf) -> Self {
        let mut book = Self::empty(root);
        let dir = book.state_dir();
        let snap = book.load_snapshot(&dir.join(SNAPSHOT));
        let covered_ino = snap
            .as_ref()
            .and_then(|s| s.get("ledger_ino"))
            .and_then(Value::as_u64);
        if let Some(doc) = &snap {
            book.has_data = true;
            book.cursor = doc.get("cursor").cloned().unwrap_or(Value::Null);
            book.seeded = doc.get("seeded").is_some_and(truthy);
            book.native = Tail {
                ino: doc.get("native_ino").and_then(Value::as_u64),
                offset: doc.get("native_offset").and_then(Value::as_u64).unwrap_or(0),
            };
        }
        let native_base = book.native.offset;
        if let Ok((ino, data)) = read_from(&dir.join(LEDGER), 0) {
            book.has_data = true;
            let (lines, end) = whole_lines(&data);
            if covered_ino != Some(ino) {
                let lines: Vec<&[u8]> = lines.collect();
                for line in lines {
                    book.fold_line(line, true, conf);
                }
            }
            book.ledger = Tail { ino: Some(ino), offset: end };
            book.pending = data.len() as u64;
        }
        book.tail_native(conf);
        book.pending = book.pending.saturating_add(book.native.offset.saturating_sub(native_base));
        if conf.ledger_max_bytes > 0 {
            if let Ok(meta) = fs::symlink_metadata(dir.join(NATIVE_LEDGER)) {
                if meta.file_type().is_file() && meta.len() > conf.ledger_max_bytes {
                    book.pending = book.pending.max(meta.len());
                }
            }
        }
        book.max_shapes = conf.book_max_shapes;
        if !book.seeded {
            book.seed(conf);
        }
        book.changed = true;
        book.notable = false;
        book
    }

    pub fn seed(&mut self, conf: &BookConf) -> bool {
        if self.seeded {
            return false;
        }
        let dir = self.state_dir();
        let path = dir.join(SEED);
        let Ok(data) = read_regular(&path) else {
            return false;
        };
        for raw in data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(event @ Value::Object(_)) = serde_json::from_slice::<Value>(raw) else {
                continue;
            };
            let keys = node_keys(&event, conf);
            let Some(cpu) = node_cpu(&event, conf) else { continue };
            if keys.is_empty() {
                continue;
            }
            let t = event.get("t").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(0.0);
            self.fold(keys, Some(cpu), None, t, conf, true, None);
        }
        self.seeded = true;
        self.has_data = true;
        let now = fleetd_infra::time::UtcTimestamp::now()
            .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        if fs::create_dir_all(&dir).is_ok() {
            let _ = write_snapshot_v2(
                &dir.join(SNAPSHOT),
                now,
                self.ledger.ino,
                &self.cursor,
                self.seeded,
                self.native,
                &self.shapes,
                &self.programs,
            );
        }
        true
    }

    fn load_snapshot(&mut self, path: &Path) -> Option<Value> {
        let bytes = read_regular(path).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = doc.as_object()?;
        let rows = obj.get("rows").and_then(Value::as_object);
        let rates = obj.get("rates").and_then(Value::as_object);
        if let Some(rows) = rows {
            for (shape_text, cells_val) in rows {
                let Some(cells) = cells_val.as_object() else { continue };
                let witnesses = rates.and_then(|r| r.get(shape_text)).and_then(Value::as_object);
                let is_programs = shape_text == PROGRAMS;
                if !is_programs {
                    let shape_k = self.shape_key(shape_text);
                    self.dirty_shapes.insert(shape_k);
                }
                for (k, cell_val) in cells {
                    let Some(values) = cell_val.as_array().filter(|a| a.len() == 10) else { continue };
                    let Some(mut out) = values.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>() else { continue };
                    if out.iter().any(|x| !x.is_finite()) {
                        continue;
                    }
                    let extra = witnesses
                        .and_then(|w| w.get(k))
                        .and_then(Value::as_array)
                        .filter(|a| a.len() == 2)
                        .and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>())
                        .filter(|a| a.iter().all(|x| x.is_finite() && *x >= 0.0))
                        .unwrap_or_else(|| vec![0.0, 0.0]);
                    out.extend(extra);
                    let cell: Cell = out.try_into().unwrap_or([0.0; WIDTH]);
                    if is_programs {
                        let fam_k: Arc<str> = Arc::from(k.as_str());
                        self.programs.insert(Arc::clone(&fam_k), cell);
                        self.dirty_fams.insert(fam_k);
                    } else {
                        let digits = k.trim_start_matches('-');
                        let key = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                            k.parse::<i64>().map(|n| n.to_string()).unwrap_or_else(|_| k.clone())
                        } else {
                            k.clone()
                        };
                        let shape = self.shape_mut(shape_text);
                        match shape.cells.iter_mut().find(|(have, _)| *have == key) {
                            Some((_, have)) => *have = cell,
                            None => shape.add((key, cell)),
                        }
                    }
                }
            }
        }
        Some(doc)
    }

    fn shape_key(&mut self, text: &str) -> Arc<str> {
        if let Some((k, _)) = self.shapes.get_key_value(text) {
            return Arc::clone(k);
        }
        self.next_seq += 1;
        let k: Arc<str> = Arc::from(text);
        self.shapes.insert(Arc::clone(&k), Shape { seq: self.next_seq, cells: Vec::new() });
        k
    }

    fn fam_key(&mut self, fam: &str) -> Arc<str> {
        if let Some((k, _)) = self.programs.get_key_value(fam) {
            return Arc::clone(k);
        }
        let k: Arc<str> = Arc::from(fam);
        self.programs.insert(Arc::clone(&k), [0.0; WIDTH]);
        k
    }

    fn shape_mut(&mut self, text: &str) -> &mut Shape {
        if !self.shapes.contains_key(text) {
            self.next_seq += 1;
            self.shapes.insert(Arc::from(text), Shape { seq: self.next_seq, cells: Vec::new() });
        }
        self.shapes.get_mut(text).expect("just inserted")
    }

    fn own(&mut self, text: &Arc<str>, key: String) -> Id {
        let shape = self.shapes.get_mut(text).expect("made by shape_key");
        if !shape.cells.iter().any(|(k, _)| *k == key) {
            shape.add((key.clone(), [0.0; WIDTH]));
        }
        Id::Own(Arc::clone(text), key)
    }

    fn cell<'a>(&'a self, id: &Id, temps: &'a [Cell]) -> &'a Cell {
        match id {
            Id::Own(text, key) => {
                &self.shapes.get(text).expect("made by own").cells.iter().find(|(k, _)| k == key).expect("made by own").1
            }
            Id::Fam(fam) => self.programs.get(fam).expect("made by credit"),
            Id::Temp(i) => &temps[*i],
        }
    }

    fn cell_mut<'a>(&'a mut self, id: &Id, temps: &'a mut [Cell]) -> &'a mut Cell {
        match id {
            Id::Own(text, key) => {
                &mut self.shapes.get_mut(text).expect("made by own").cells.iter_mut().find(|(k, _)| k == key).expect("made by own").1
            }
            Id::Fam(fam) => self.programs.get_mut(fam).expect("made by credit"),
            Id::Temp(i) => &mut temps[*i],
        }
    }

    /// Whether `key` has proven light by its own cells or its family's.
    fn proven_light(&self, key: &Key, n: usize, credit: usize, conf: &BookConf) -> bool {
        self.shapes.get(key.text.as_str()).is_some_and(|s| {
            s.cells.iter().any(|(at, c)| {
                (*at == key.bucket || key.repo().is_some_and(|r| at.strip_prefix("r:") == Some(r))) && light(c, n, credit, conf)
            })
        }) || self.programs.get(family(&key.text).as_str()).is_some_and(|c| light(c, n, credit, conf))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn credit(
        &mut self,
        keys: &[Key],
        value: f64,
        hit: bool,
        (n, credit, stamp, last): (usize, usize, usize, usize),
        now: f64,
        conf: &BookConf,
        node: bool,
        wall: Option<f64>,
        rate: Option<f64>,
    ) {
        if credit == H && !node && keys.len() > 1 {
            let call = Key {
                text: keys.iter().map(|k| k.text.as_str()).collect::<Vec<_>>().join(CALL),
                bucket: keys[0].bucket.clone(),
                repo: keys[0].repo.clone(),
            };
            let known = self.shapes.get(call.text.as_str()).is_some_and(|s| {
                s.cells.iter().any(|(at, _)| match call.repo() {
                    Some(repo) => at.strip_prefix("r:") == Some(repo),
                    None => *at == call.bucket,
                })
            });
            let unproven = || keys.iter().any(|k| !detached_send(&k.text) && !self.proven_light(k, n, credit, conf));
            if known || (hit && unproven()) {
                self.credit(&[call], value, hit, (n, credit, stamp, last), now, conf, node, wall, rate);
            }
            if hit {
                return;
            }
        }
        let mut temps: Vec<Cell> = Vec::new();
        let mut units: Vec<(Vec<Id>, Id)> = Vec::with_capacity(keys.len());
        for key in keys {
            let shape_k = self.shape_key(&key.text);
            self.dirty_shapes.insert(Arc::clone(&shape_k));
            if let Some((ref mut f_shapes, _)) = self.folding {
                f_shapes.insert(Arc::clone(&shape_k));
            }
            if node {
                let mut own = vec![self.own(&shape_k, format!("{NODE}{}", key.bucket))];
                if let Some(repo) = key.repo() {
                    own.push(self.own(&shape_k, format!("{NODE}r:{repo}")));
                }
                temps.push([0.0; WIDTH]);
                units.push((own, Id::Temp(temps.len() - 1)));
                continue;
            }
            let mut own = vec![self.own(&shape_k, key.bucket.clone())];
            if let Some(repo) = key.repo() {
                own.push(self.own(&shape_k, format!("r:{repo}")));
            }
            let fam = family(&key.text);
            let fam_k = self.fam_key(&fam);
            self.dirty_fams.insert(Arc::clone(&fam_k));
            if let Some((_, ref mut f_fams)) = self.folding {
                f_fams.insert(Arc::clone(&fam_k));
            }
            units.push((own, Id::Fam(fam_k)));
        }
        let mut blamed: Vec<usize> = Vec::new();
        let mut share = 0.0;
        if hit {
            let unproven: Vec<usize> = (0..units.len())
                .filter(|&i| {
                    let (own, parent) = &units[i];
                    !own.iter().any(|c| light(self.cell(c, &temps), n, credit, conf))
                        && !light(self.cell(parent, &temps), n, credit, conf)
                })
                .collect();
            share = if unproven.is_empty() { 1.0 / units.len() as f64 } else { 1.0 };
            blamed = if unproven.is_empty() { (0..units.len()).collect() } else { unproven };
        }
        let mut spent: HashMap<Id, f64> = HashMap::new();
        for (i, (own, parent)) in units.iter().enumerate() {
            let part = if !hit || (blamed.len() == 1 && blamed[0] == i) { value } else { continue };
            for x in own.iter().chain(std::iter::once(parent)) {
                let have = spent.get(x).copied().unwrap_or(0.0);
                spent.insert(x.clone(), if have >= part { have } else { part });
            }
        }
        let mut seen: HashSet<Id> = HashSet::new();
        for (own, parent) in &units {
            for x in own.iter().chain(std::iter::once(parent)) {
                if !seen.insert(x.clone()) {
                    continue;
                }
                let part = spent.get(x).copied();
                let c = self.cell_mut(x, &mut temps);
                let first = c[n] <= 0.0;
                c[n] = c[n] * conf.fade + 1.0;
                c[credit] *= conf.fade;
                if now > c[SEEN] {
                    c[SEEN] = now;
                }
                if credit == H {
                    if let Some(part) = part {
                        let previous_rate_cost = c[E_R] * c[E_W];
                        c[E_H] = if first {
                            part
                        } else {
                            c[E_H] * conf.cost_fade + part * (1.0 - conf.cost_fade)
                        };
                        c[E_W] = match wall {
                            None => 0.0,
                            Some(w) if first => w,
                            Some(w) => c[E_W] * conf.cost_fade + w * (1.0 - conf.cost_fade),
                        };
                        let measured_rate = match (rate, wall) {
                            (Some(r), _) => r,
                            (None, Some(w)) if w != 0.0 => value / w,
                            _ => 0.0,
                        };
                        let rate_cost = measured_rate * wall.unwrap_or(0.0);
                        c[E_R] = if c[E_W] != 0.0 {
                            (if first {
                                rate_cost
                            } else {
                                previous_rate_cost * conf.cost_fade + rate_cost * (1.0 - conf.cost_fade)
                            }) / c[E_W]
                        } else {
                            0.0
                        };
                    }
                }
            }
        }
        if !hit {
            return;
        }
        for i in blamed {
            let (own, parent) = units[i].clone();
            for x in own.iter().chain(std::iter::once(&parent)) {
                let c = self.cell_mut(x, &mut temps);
                c[credit] += share;
                c[stamp] = now;
                c[last] = value;
            }
        }
    }

    /// Fold one call's CPU and wall measurements (`hubcost._fold`).
    #[allow(clippy::too_many_arguments)]
    pub fn fold(
        &mut self,
        keys: Vec<Key>,
        cpu: Option<f64>,
        wall: Option<f64>,
        now: f64,
        conf: &BookConf,
        node: bool,
        rate: Option<f64>,
    ) {
        let mut seen = HashSet::new();
        let keys: Vec<Key> = keys.into_iter().filter(|k| seen.insert(k.clone())).collect();
        self.max_shapes = conf.book_max_shapes;
        if keys.is_empty() {
            return;
        }
        self.has_data = true;
        if let Some(cpu) = cpu {
            let rate = rate.filter(|r| r.is_finite() && *r >= 0.0);
            self.credit(&keys, cpu, cpu_heavy(cpu, wall, conf, rate), (N_H, H, T_H, V_H), now, conf, node, wall, rate);
        }
        if let Some(wall) = wall {
            self.credit(&keys, wall, wall >= conf.background_wall_s, (N_L, L, T_L, V_L), now, conf, node, None, None);
        }
        self.changed = true;
        if cpu.is_some_and(|c| cpu_heavy(c, wall, conf, rate))
            || wall.is_some_and(|w| w >= conf.background_wall_s)
            || node
        {
            self.notable = true;
        }
    }

    /// Fold one JSONL ledger line (`control`: true for `hub-cost.jsonl`, false for `hub-cost-native.jsonl`).
    pub fn fold_line(&mut self, line: &[u8], control: bool, conf: &BookConf) {
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(line) else { return };
        if let Some(cursor) = row.get("o") {
            self.cursor = cursor.clone();
            return;
        }
        if control && row.contains_key("seeded") {
            self.seeded = true;
            return;
        }
        let Some(raw) = row.get("k").and_then(Value::as_array) else { return };
        let Some(keys) = raw.iter().map(Key::parse).collect::<Option<Vec<Key>>>() else { return };
        let (Ok(cpu), Ok(wall)) = (number(row.get("c")), number(row.get("w"))) else { return };
        let Ok(t) = number(row.get("t")) else { return };
        let rate = number(row.get("r")).ok().flatten();
        let node = row.get("n").is_some_and(truthy);
        self.fold(keys, cpu, wall, t.unwrap_or(0.0), conf, node, rate);
    }

    /// Tail `hub-cost-native.jsonl` past its last read offset.
    pub fn tail_native(&mut self, conf: &BookConf) {
        let path = self.state_dir().join(NATIVE_LEDGER);
        let Ok(meta) = fs::symlink_metadata(&path) else { return };
        if !meta.file_type().is_file() {
            return;
        }
        self.has_data = true;
        let mut offset = self.native.offset;
        if self.native.ino != Some(meta.ino()) || meta.len() < offset {
            offset = 0;
        }
        if meta.len() == offset {
            self.native = Tail { ino: Some(meta.ino()), offset };
            return;
        }
        let Ok((ino, data)) = read_from(&path, offset) else { return };
        let (lines, end) = whole_lines(&data);
        let lines: Vec<&[u8]> = lines.collect();
        for line in lines {
            self.fold_line(line, false, conf);
        }
        self.native = Tail { ino: Some(ino), offset: offset + end };
    }

    /// Tail `hub-cost.jsonl` (and `.1` across rotation) past its last read offset.
    pub fn tail_ledger(&mut self, conf: &BookConf) {
        let path = self.state_dir().join(LEDGER);
        let Ok(meta) = fs::symlink_metadata(&path) else { return };
        if !meta.file_type().is_file() {
            return;
        }
        self.has_data = true;
        let mut tail = self.ledger;
        if tail.ino.is_some() && tail.ino != Some(meta.ino()) {
            let old = self.state_dir().join(format!("{LEDGER}.1"));
            if fs::symlink_metadata(&old).is_ok_and(|m| m.file_type().is_file() && Some(m.ino()) == tail.ino) {
                if let Ok((_, data)) = read_from(&old, tail.offset) {
                    let (lines, end) = whole_lines(&data);
                    let lines: Vec<&[u8]> = lines.collect();
                    for line in lines {
                        self.fold_line(line, true, conf);
                    }
                    self.pending = self.pending.saturating_add(end);
                }
            }
            tail = Tail { ino: Some(meta.ino()), offset: 0 };
        }
        if meta.len() < tail.offset {
            tail.offset = 0;
        }
        if meta.len() == tail.offset {
            self.ledger = Tail { ino: Some(meta.ino()), offset: tail.offset };
            return;
        }
        let Ok((ino, data)) = read_from(&path, tail.offset) else { return };
        let (lines, end) = whole_lines(&data);
        let lines: Vec<&[u8]> = lines.collect();
        for line in lines {
            self.fold_line(line, true, conf);
        }
        self.pending = self.pending.saturating_add(end);
        self.ledger = Tail { ino: Some(ino), offset: tail.offset + end };
    }

    /// Tail both ledgers past their last read offsets.
    pub fn tail(&mut self, conf: &BookConf) {
        self.max_shapes = conf.book_max_shapes;
        let before = self.native.offset;
        let native_ino = self.native.ino;
        self.tail_ledger(conf);
        self.tail_native(conf);
        if self.native.ino == native_ino {
            self.pending = self.pending.saturating_add(self.native.offset.saturating_sub(before));
        } else {
            self.pending = self.pending.saturating_add(self.native.offset);
        }
    }

    /// Whether compaction into `hub-cost.book.json` is due: either unfolded ledger bytes exceed
    /// `ledger_max_bytes`, or in-memory shapes/programs exceed `book_max_shapes` (immediately on
    /// load before the first compaction, or past steady-state headroom thereafter).
    pub fn fold_due(&self, conf: &BookConf) -> bool {
        (conf.ledger_max_bytes > 0 && self.pending > conf.ledger_max_bytes)
            || self.over_cap_with_repos(conf.book_max_shapes, conf.max_repo_cells)
    }

    /// Tail `conf.fab_cost_journal` past `self.cursor` (`[ino, offset]`, following `.1` rotation),
    /// fold events with `node = true` via [`node_keys`] and [`node_cpu`], and advance `self.cursor`.
    pub fn feed_fab_cost(&mut self, conf: &BookConf) -> usize {
        let Some(batch) = read_fab_cost_batch(&self.cursor, conf) else {
            return 0;
        };
        let count = batch.raw_lines;
        let next_cursor = json!([batch.ino, batch.offset]);
        if append_native_fab_batch(&self.root, &batch.events, &next_cursor).is_ok() {
            let before = self.native.offset;
            let native_ino = self.native.ino;
            self.tail_native(conf);
            if self.native.ino == native_ino {
                self.pending = self.pending.saturating_add(self.native.offset.saturating_sub(before));
            } else {
                self.pending = self.pending.saturating_add(self.native.offset);
            }
            self.cursor = next_cursor;
            self.has_data = true;
        } else {
            for (keys, cpu, t) in batch.events {
                self.fold(keys, Some(cpu), None, t, conf, true, None);
            }
            self.cursor = next_cursor;
            self.has_data = true;
        }
        count
    }
}

struct FabCostBatch {
    raw_lines: usize,
    ino: u64,
    offset: u64,
    events: Vec<(Vec<Key>, f64, f64)>,
}

fn parse_cursor(v: &Value) -> (Option<u64>, u64) {
    let Some(arr) = v.as_array() else { return (None, 0) };
    let ino = arr.first().and_then(Value::as_u64);
    let offset = arr.get(1).and_then(Value::as_u64).unwrap_or(0);
    (ino, offset)
}

fn read_fab_cost_batch(cursor: &Value, conf: &BookConf) -> Option<FabCostBatch> {
    let journal = conf.fab_cost_journal.trim();
    if journal.is_empty() {
        return None;
    }
    let path = Path::new(journal);
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let (cur_ino, mut cur_off) = parse_cursor(cursor);
    if cur_ino == Some(meta.ino()) && cur_off == meta.len() {
        return None;
    }
    let mut raw_lines: Vec<Vec<u8>> = Vec::new();
    if cur_ino.is_some() && cur_ino != Some(meta.ino()) {
        let rotated = PathBuf::from(format!("{journal}.1"));
        if fs::symlink_metadata(&rotated)
            .is_ok_and(|m| m.file_type().is_file() && Some(m.ino()) == cur_ino)
        {
            if let Ok((_, data)) = read_from(&rotated, cur_off) {
                let (lines, _) = whole_lines(&data);
                raw_lines.extend(lines.map(|l| l.to_vec()));
            }
        }
        cur_off = 0;
    }
    if cur_ino.is_none() || meta.len() < cur_off {
        cur_off = 0;
    }
    let (read_ino, data) = read_from(path, cur_off).ok()?;
    let (lines, consumed) = whole_lines(&data);
    raw_lines.extend(lines.map(|l| l.to_vec()));
    let new_offset = cur_off.saturating_add(consumed);
    let now = fleetd_infra::time::UtcTimestamp::now()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0);
    let mut events = Vec::new();
    for raw in &raw_lines {
        let Ok(event @ Value::Object(_)) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let keys = node_keys(&event, conf);
        let Some(cpu) = node_cpu(&event, conf) else { continue };
        if keys.is_empty() {
            continue;
        }
        let t = event.get("t").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(now);
        events.push((keys, cpu, t));
    }
    Some(FabCostBatch {
        raw_lines: raw_lines.len(),
        ino: read_ino,
        offset: new_offset,
        events,
    })
}

fn append_native_fab_batch(
    state_root: &Path,
    events: &[(Vec<Key>, f64, f64)],
    cursor: &Value,
) -> io::Result<()> {
    if state_root.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "empty state_root"));
    }
    let mut bytes = Vec::new();
    for (keys, cpu, t) in events {
        let raw_keys: Vec<Value> = keys
            .iter()
            .map(|k| match k.repo() {
                Some(r) => json!([k.text, k.bucket, r]),
                None => json!([k.text, k.bucket]),
            })
            .collect();
        let row = json!({
            "k": raw_keys,
            "c": finite_json(*cpu),
            "w": Value::Null,
            "t": finite_json(py_round(*t, 1)),
            "n": 1,
        });
        serde_json::to_writer(&mut bytes, &row).map_err(json_io)?;
        bytes.push(b'\n');
    }
    let cur_row = json!({ "o": cursor });
    serde_json::to_writer(&mut bytes, &cur_row).map_err(json_io)?;
    bytes.push(b'\n');
    let dir = state_root.join(".state");
    fs::create_dir_all(&dir)?;
    let path = dir.join(NATIVE_LEDGER);
    let mut file = open_no_follow(
        &path,
        OpenOptions::new().create(true).append(true).mode(0o644),
        false,
    )?;
    file.write_all(&bytes)
}

#[allow(clippy::too_many_arguments)]
fn write_snapshot_v2(
    path: &Path,
    now: f64,
    ledger_ino: Option<u64>,
    cursor: &Value,
    seeded: bool,
    native: Tail,
    shapes: &HashMap<Arc<str>, Shape>,
    programs: &HashMap<Arc<str>, Cell>,
) -> io::Result<()> {
    let mut staged = StagedReplace::create(path, ReplaceOptions { mode: 0o644 })?;
    let mut ordered: Vec<(&Arc<str>, &Shape)> = shapes.iter().collect();
    ordered.sort_by_key(|(_, s)| s.seq);

    {
        let mut w = BufWriter::with_capacity(64 * 1024, staged.file_mut());
        let snap = SnapshotV2Json {
            t: py_round(now, 1),
            cursor,
            seeded,
            ledger_ino,
            native_offset: native.offset,
            native_ino: native.ino,
            programs,
            ordered: &ordered,
        };
        serde_json::to_writer(&mut w, &snap).map_err(json_io)?;
        w.flush()?;
    }
    staged.commit_unsynced()?;
    prune_stale_staged_tmps(path);
    Ok(())
}

/// Metrics returned by [`SharedBook::compact_batched`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoldStats {
    pub copied_shapes: usize,
    pub dropped_shapes: usize,
    pub dropped_fams: usize,
    pub lock_holds: usize,
    pub max_shapes_per_hold: usize,
}

/// Metrics returned by [`SharedBook::publish_batched`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishStats {
    pub rows: usize,
    pub programs: usize,
    pub lock_holds: usize,
    pub max_shapes_per_hold: usize,
    pub bytes: usize,
}

/// Deterministic test hook points during [`SharedBook::compact_batched_with_hook`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactHook {
    AfterCopyBatch(usize),
    BeforeSort,
    AfterTrimBatch(usize),
    BeforeFinalHold,
}

/// Deterministic test hook points during [`SharedBook::publish_batched_with_hook`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishHook {
    AfterSwap,
    AfterShapeBatch(usize),
    AfterFamBatch(usize),
}

#[derive(Default)]
struct PublishState {
    initialized: bool,
    last_disk_path: Option<PathBuf>,
    last_disk_at: Option<f64>,
    base_disk_at: Option<f64>,
    base_pub_at: Option<f64>,
    base_size: u64,
    last_disk_sig: Option<fleetd_infra::tail::StatKey>,
    last_rows: usize,
    last_programs: usize,
    delta_bytes: u64,
    delta_lines: usize,
}

impl PublishState {
    fn tick_fresh_stamp(&self, path: &Path, ttl_s: f64, now: f64) -> Option<fleetd_infra::tail::StatKey> {
        if self.initialized
            && self.last_disk_path.as_deref() == Some(path)
            && self.last_disk_at.is_some_and(|t| now >= t && now - t < (ttl_s * 0.5).max(1.0))
        {
            self.last_disk_sig
        } else {
            None
        }
    }

    fn fresh_stamp(&self, path: &Path, ttl_s: f64, now: f64) -> Option<fleetd_infra::tail::StatKey> {
        if self.delta_lines == 0 {
            self.tick_fresh_stamp(path, ttl_s, now)
        } else {
            None
        }
    }
}

struct FoldingGuard<'a> {
    book: &'a RwLock<Book>,
    armed: bool,
}

impl Drop for FoldingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.folding = None;
        }
    }
}

/// Strict lock order: `publish_state` or `ledger_lock` BEFORE `book`, never reversed; `book` is
/// never held while acquiring `crate::published::write_guard()`.
pub struct SharedBook {
    book: Arc<RwLock<Book>>,
    publish_state: Mutex<PublishState>,
    ledger_lock: Mutex<()>,
}

impl SharedBook {
    pub fn new(book: Book) -> Self {
        Self {
            book: Arc::new(RwLock::new(book)),
            publish_state: Mutex::new(PublishState::default()),
            ledger_lock: Mutex::new(()),
        }
    }

    pub fn load(root: &Path, conf: &BookConf) -> Self {
        Self::new(Book::load(root, conf))
    }

    pub(crate) fn book_arc(&self) -> Arc<RwLock<Book>> {
        Arc::clone(&self.book)
    }

    pub fn has_backing_data(&self) -> bool {
        self.book.read().unwrap_or_else(|e| e.into_inner()).has_backing_data()
    }

    pub fn fold_due(&self, conf: &BookConf) -> bool {
        self.book.read().unwrap_or_else(|e| e.into_inner()).fold_due(conf)
    }

    pub fn tail(&self, conf: &BookConf) {
        self.book.write().unwrap_or_else(|e| e.into_inner()).tail(conf);
    }

    /// Tail `conf.fab_cost_journal` past `self.cursor` (`[ino, offset]`, following `.1` rotation),
    /// folding new fab node events with `node = true` (`node_cpu` + `node_keys`) and advancing `self.cursor`.
    /// Performs file I/O and JSON parsing outside the book lock (`ledger_lock` -> `book` lock order).
    pub fn feed_fab_cost(&self, conf: &BookConf) -> usize {
        if conf.fab_cost_journal.trim().is_empty() {
            return 0;
        }
        let _ledger_guard = self.ledger_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (cursor, root) = {
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            (b.cursor.clone(), b.root.clone())
        };
        let Some(batch) = read_fab_cost_batch(&cursor, conf) else {
            return 0;
        };
        let count = batch.raw_lines;
        let next_cursor = json!([batch.ino, batch.offset]);
        let persisted = append_native_fab_batch(&root, &batch.events, &next_cursor).is_ok();
        let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
        if persisted {
            let before = b.native.offset;
            let native_ino = b.native.ino;
            b.tail_native(conf);
            if b.native.ino == native_ino {
                b.pending = b.pending.saturating_add(b.native.offset.saturating_sub(before));
            } else {
                b.pending = b.pending.saturating_add(b.native.offset);
            }
        } else {
            for (keys, cpu, t) in batch.events {
                b.fold(keys, Some(cpu), None, t, conf, true, None);
            }
        }
        b.cursor = next_cursor;
        b.has_data = true;
        count
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fold(
        &self,
        keys: Vec<Key>,
        cpu: Option<f64>,
        wall: Option<f64>,
        now: f64,
        conf: &BookConf,
        node: bool,
        rate: Option<f64>,
    ) {
        self.book
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .fold(keys, cpu, wall, now, conf, node, rate);
    }

    pub fn compact_batched(&self, conf: &BookConf, now: f64) -> io::Result<FoldStats> {
        self.compact_batched_with_hook(conf, now, |_| {})
    }

    /// [`Self::compact_batched`] with deterministic out-of-lock hook points for concurrency tests.
    pub fn compact_batched_with_hook<F>(&self, conf: &BookConf, now: f64, mut hook: F) -> io::Result<FoldStats>
    where
        F: FnMut(CompactHook),
    {
        let _ledger_guard = self.ledger_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut lock_holds = 0usize;
        let mut max_shapes_per_hold = 0usize;

        // Hold 1: copy key lists and arm mid-fold credit tracking.
        let (names, fams) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            let names: Vec<Arc<str>> = b.shapes.keys().cloned().collect();
            let fams: Vec<Arc<str>> = b.programs.keys().cloned().collect();
            b.folding = Some((HashSet::new(), HashSet::new()));
            lock_holds += 1;
            (names, fams)
        };
        let mut guard = FoldingGuard { book: &self.book, armed: true };

        // Copy loop in chunks of PUBLISH_BATCH (50).
        let mut cells: HashMap<Arc<str>, Shape> = HashMap::with_capacity(names.len());
        for (batch_idx, chunk) in names.chunks(PUBLISH_BATCH).enumerate() {
            {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                for text in chunk {
                    if let Some(shape) = b.shapes.get(text) {
                        cells.insert(Arc::clone(text), shape.clone());
                    }
                }
                lock_holds += 1;
                max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
            }
            hook(CompactHook::AfterCopyBatch(batch_idx));
        }
        let mut fcells: HashMap<Arc<str>, Cell> = HashMap::with_capacity(fams.len());
        for chunk in fams.chunks(PUBLISH_BATCH) {
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            for fam in chunk {
                if let Some(cell) = b.programs.get(fam) {
                    fcells.insert(Arc::clone(fam), *cell);
                }
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
        }

        // Out-of-lock: prune stale cells (> stale_s) and excess per-shape repo cells, then sort by (seen(), seq).
        hook(CompactHook::BeforeSort);
        let mut pruned_shapes: Vec<Arc<str>> = Vec::new();
        let mut drop_shapes: Vec<Arc<str>> = Vec::new();
        for (name, shape) in &mut cells {
            if prune_shape_cells(shape, now, conf.stale_s, conf.max_repo_cells) > 0 {
                if shape.cells.is_empty() {
                    drop_shapes.push(Arc::clone(name));
                } else {
                    pruned_shapes.push(Arc::clone(name));
                }
            }
        }
        let keep = conf.book_max_shapes;
        let emptied: HashSet<&str> = drop_shapes.iter().map(AsRef::<str>::as_ref).collect();
        let remaining = cells.len().saturating_sub(drop_shapes.len());
        if keep > 0 && remaining > keep {
            let mut order: Vec<(f64, u64, Arc<str>)> = cells
                .iter()
                .filter(|(t, _)| !emptied.contains::<str>(*t))
                .map(|(t, s)| (s.seen(), s.seq, Arc::clone(t)))
                .collect();
            order.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.1.cmp(&b.1))
            });
            drop_shapes.extend(order.into_iter().take(remaining - keep).map(|(_, _, t)| t));
        }
        let gone: HashSet<&str> = drop_shapes.iter().map(AsRef::<str>::as_ref).collect();
        pruned_shapes.retain(|k| !gone.contains::<str>(k));
        let named: HashSet<String> = cells
            .keys()
            .filter(|k| !gone.contains::<str>(*k))
            .map(|k| family(k))
            .collect();
        let unnamed: Vec<Arc<str>> = fcells
            .keys()
            .filter(|f| !named.contains::<str>(*f))
            .cloned()
            .collect();

        // Trim loop in chunks of PUBLISH_BATCH (50), preserving anything credited mid-fold.
        for chunk in pruned_shapes.chunks(PUBLISH_BATCH) {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            for text in chunk {
                if b.folding.as_ref().is_some_and(|(s, _)| s.contains(text)) {
                    continue;
                }
                if let Some(shape) = b.shapes.get_mut(text) {
                    if prune_shape_cells(shape, now, conf.stale_s, conf.max_repo_cells) > 0 {
                        b.changed = true;
                        b.dirty_shapes.insert(Arc::clone(text));
                    }
                }
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
        }
        let mut dropped_shapes = 0usize;
        for (batch_idx, chunk) in drop_shapes.chunks(PUBLISH_BATCH).enumerate() {
            {
                let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
                for text in chunk {
                    if b.folding.as_ref().is_some_and(|(s, _)| s.contains(text)) {
                        continue;
                    }
                    if b.shapes.remove(text).is_some() {
                        dropped_shapes += 1;
                        b.changed = true;
                    }
                    cells.remove(text);
                    b.dirty_shapes.insert(Arc::clone(text));
                }
                lock_holds += 1;
                max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
            }
            hook(CompactHook::AfterTrimBatch(batch_idx));
        }
        let mut dropped_fams = 0usize;
        for chunk in unnamed.chunks(PUBLISH_BATCH) {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            let named_since: HashSet<String> = b
                .folding
                .as_ref()
                .map(|(s, _)| s.iter().map(|k| family(k)).collect())
                .unwrap_or_default();
            for fam in chunk {
                let touched = b.folding.as_ref().is_some_and(|(_, f)| f.contains(fam))
                    || named_since.contains::<str>(fam);
                if touched {
                    continue;
                }
                if b.programs.remove(fam).is_some() {
                    dropped_fams += 1;
                    b.changed = true;
                }
                fcells.remove(fam);
                b.dirty_fams.insert(Arc::clone(fam));
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
        }

        // Final hold: tail both ledgers before rotation (the native tail is what the snapshot's `native_offset`
        // covers, so the compaction-time trim below drops every folded row), disarm folding, re-copy mid-fold
        // credits, capture meta.
        hook(CompactHook::BeforeFinalHold);
        let (root, cursor, seeded, native, taken_pending) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.tail_ledger(conf);
            b.tail_native(conf);
            let (again_shapes, again_fams) = b.folding.take().unwrap_or_default();
            guard.armed = false;
            for text in &again_shapes {
                if let Some(shape) = b.shapes.get(text) {
                    cells.insert(Arc::clone(text), shape.clone());
                }
            }
            for fam in &again_fams {
                if let Some(cell) = b.programs.get(fam) {
                    fcells.insert(Arc::clone(fam), *cell);
                }
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold
                .max(again_shapes.len())
                .max(again_fams.len());
            (b.root.clone(), b.cursor.clone(), b.seeded, b.native, b.pending)
        };

        // Out-of-lock: stream v2 snapshot directly into a staged file without fsync, rotate legacy ledger to .1.
        let dir = root.join(".state");
        let ledger = dir.join(LEDGER);
        let ledger_ino = fs::symlink_metadata(&ledger)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.ino());
        fs::create_dir_all(&dir)?;
        write_snapshot_v2(
            &dir.join(SNAPSHOT),
            now,
            ledger_ino,
            &cursor,
            seeded,
            native,
            &cells,
            &fcells,
        )?;
        if ledger_ino.is_some() {
            match fs::rename(&ledger, dir.join(format!("{LEDGER}.1"))) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // Gate-2 memory: the snapshot just written covers `native.offset`, so the append-only native ledger keeps only its
        // unfolded suffix — the folded prefix is what made it grow without bound.
        trim_native_ledger(&dir.join(NATIVE_LEDGER), native)?;
        {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.pending = b.pending.saturating_sub(taken_pending);
            b.has_data = true;
            b.max_shapes = conf.book_max_shapes;
            b.compacted_once = true;
            lock_holds += 1;
        }
        Ok(FoldStats {
            copied_shapes: cells.len(),
            dropped_shapes,
            dropped_fams,
            lock_holds,
            max_shapes_per_hold,
        })
    }

    fn refresh_if_unchanged(&self, path: &Path, sig: fleetd_infra::tail::StatKey, pub_at: f64) -> bool {
        let _write = crate::published::write_guard();
        if fleetd_infra::tail::stat_key(path).ok().flatten() != Some(sig) {
            return false;
        }
        crate::published::refresh_book_at(path, sig, pub_at, Arc::clone(&self.book));
        true
    }

    /// Append one compact delta line to `hub-cost-book.delta.jsonl` carrying only shapes/programs
    /// dirtied since the last base/delta checkpoint plus a fresh `published_at`. Returns `Ok(false)`
    /// whenever a full compaction rewrite of `path` is required (first publish, small base, external
    /// modification, or delta size/line/age threshold reached).
    fn try_append_book_delta(&self, path: &Path, ttl_s: f64, now: f64) -> io::Result<bool> {
        let mut state = self.publish_state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.initialized
            || state.last_disk_path.as_deref() != Some(path)
            || state.base_size < BOOK_DELTA_MIN_BASE_BYTES
            || state.delta_lines >= BOOK_DELTA_COMPACT_LINES
        {
            return Ok(false);
        }
        if !state
            .base_disk_at
            .is_some_and(|t| now >= t && now - t < BOOK_DELTA_COMPACT_AGE_S)
        {
            return Ok(false);
        }
        let Some(base_sig) = state.last_disk_sig else {
            return Ok(false);
        };
        let Some(base_pub_at) = state.base_pub_at else {
            return Ok(false);
        };
        if fleetd_infra::tail::stat_key(path).ok().flatten() != Some(base_sig) {
            return Ok(false);
        }

        // Short Hold 1: swap dirty sets (strict lock order: publish_state -> book).
        let (dirty_shapes, dirty_fams) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            if b.over_cap(b.max_shapes) {
                return Ok(false);
            }
            b.notable = false;
            b.changed = false;
            let s: Vec<Arc<str>> = b.dirty_shapes.drain().collect();
            let f: Vec<Arc<str>> = b.dirty_fams.drain().collect();
            (s, f)
        };

        // Format only the dirty shapes/families in short PUBLISH_BATCH holds.
        let mut rows_map = Map::new();
        for chunk in dirty_shapes.chunks(PUBLISH_BATCH) {
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            for key in chunk {
                let val = b.shapes.get(key).and_then(publish_entry_json).unwrap_or(Value::Null);
                rows_map.insert(key.to_string(), val);
            }
        }
        let mut progs_map = Map::new();
        for chunk in dirty_fams.chunks(PUBLISH_BATCH) {
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            for fam in chunk {
                let val = b
                    .programs
                    .get(fam)
                    .copied()
                    .filter(cell_notable)
                    .map_or(Value::Null, |c| cell_json(&c, Some(4)));
                progs_map.insert(fam.to_string(), val);
            }
        }

        let pub_at = clean_finite(py_round(now, 3));
        let line = BookDeltaLine {
            v: crate::hubcost::BOOK_VERSION,
            base_ino: base_sig.ino,
            base_size: base_sig.size,
            base_at: base_pub_at,
            published_at: pub_at,
            ttl_s: clean_finite(ttl_s),
            rows: &rows_map,
            programs: &progs_map,
        };
        let mut buf: Vec<u8> = Vec::with_capacity(256);
        serde_json::to_writer(&mut buf, &line).map_err(json_io)?;
        buf.push(b'\n');

        let line_bytes = buf.len() as u64;
        if state.delta_bytes.saturating_add(line_bytes) >= BOOK_DELTA_COMPACT_BYTES
            || line_bytes.saturating_mul(2) >= state.base_size
        {
            return Ok(false);
        }

        let delta = book_delta_path(path);
        let _write = crate::published::write_guard();
        if fleetd_infra::tail::stat_key(path).ok().flatten() != Some(base_sig) {
            return Ok(false);
        }
        if state.delta_lines == 0 {
            fleetd_infra::fs::replace_unsynced(&delta, &buf, ReplaceOptions { mode: 0o644 })
                .map_err(|e| io::Error::other(e.to_string()))?;
            state.delta_bytes = line_bytes;
            state.delta_lines = 1;
        } else {
            let Ok(mut f) = open_no_follow(&delta, OpenOptions::new().write(true).append(true), false) else {
                return Ok(false);
            };
            let Ok(dmeta) = f.metadata() else {
                return Ok(false);
            };
            if !dmeta.is_file() || dmeta.len() != state.delta_bytes {
                return Ok(false);
            }
            f.write_all(&buf)?;
            state.delta_bytes = state.delta_bytes.saturating_add(line_bytes);
            state.delta_lines += 1;
        }
        crate::published::refresh_book_at(path, base_sig, pub_at, Arc::clone(&self.book));
        state.last_disk_at = Some(now);
        Ok(true)
    }

    /// The resident has just tailed the append ledgers. Its readers share this book, and restart
    /// replays those ledgers, not the v1 export. Refresh the live view each tick; at half-TTL append
    /// only dirty entries and a fresh `published_at` to `hub-cost-book.delta.jsonl` so disk-only
    /// readers stay fresh without rewriting the multi-megabyte base book; compact back to a full
    /// export only past the hourly/2 MiB bound or immediately on a missing or replaced base file.
    pub(crate) fn publish_tick(&self, path: &Path, ttl_s: f64, now: f64) -> io::Result<()> {
        {
            let state = self.publish_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sig) = state.tick_fresh_stamp(path, ttl_s, now) {
                if self.refresh_if_unchanged(path, sig, clean_finite(py_round(now, 3))) {
                    return Ok(());
                }
            }
        }
        if self.try_append_book_delta(path, ttl_s, now)? {
            return Ok(());
        }
        self.publish_batched(path, ttl_s, now, true).map(|_| ())
    }

    pub fn publish_batched(&self, path: &Path, ttl_s: f64, now: f64, full: bool) -> io::Result<PublishStats> {
        self.publish_batched_with_hook(path, ttl_s, now, full, |_| {})
    }

    /// [`Self::publish_batched`] with deterministic out-of-lock hook points for concurrency tests.
    pub fn publish_batched_with_hook<F>(
        &self,
        path: &Path,
        ttl_s: f64,
        now: f64,
        full: bool,
        mut hook: F,
    ) -> io::Result<PublishStats>
    where
        F: FnMut(PublishHook),
    {
        let mut state = self.publish_state.lock().unwrap_or_else(|e| e.into_inner());
        let pub_at = clean_finite(py_round(now, 3));
        let on_disk_sig = if full { None } else { state.fresh_stamp(path, ttl_s, now) };

        let mut lock_holds = 0usize;

        // Hold 1: clear notable/changed, swap dirty sets, and capture key lists BEFORE releasing
        // Hold 1 when streaming so mid-publish credits in `AfterSwap` land in the new dirty set.
        let (disk_fresh_sig, mut shape_keys, mut fam_keys, keep) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.notable = false;
            b.changed = false;
            let dirty_shapes = std::mem::take(&mut b.dirty_shapes);
            let dirty_fams = std::mem::take(&mut b.dirty_fams);
            let keep = b.max_shapes;
            lock_holds += 1;
            let fresh_sig = on_disk_sig.filter(|_| {
                dirty_shapes.is_empty() && dirty_fams.is_empty() && !b.over_cap(keep)
            });
            if fresh_sig.is_some() {
                (fresh_sig, Vec::new(), Vec::new(), keep)
            } else {
                let s: Vec<Arc<str>> = b.shapes.keys().cloned().collect();
                let f: Vec<Arc<str>> = b.programs.keys().cloned().collect();
                (None, s, f, keep)
            }
        };
        hook(PublishHook::AfterSwap);

        // Quiet tick fast path: book has no dirty entries and the file on disk still matches our
        // fresh write within half-TTL — refresh in-process `published_at` without rewriting disk.
        if let Some(sig) = disk_fresh_sig {
            if self.refresh_if_unchanged(path, sig, pub_at) {
                return Ok(PublishStats {
                    rows: state.last_rows,
                    programs: state.last_programs,
                    lock_holds,
                    max_shapes_per_hold: 0,
                    bytes: 0,
                });
            }
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            shape_keys = b.shapes.keys().cloned().collect();
            fam_keys = b.programs.keys().cloned().collect();
            lock_holds += 1;
        }

        // Enforce `book_max_shapes` (and drop unnamed/orphan programs) on publish too, using the
        // same deterministic `(seen(), seq)` ordering and `PUBLISH_BATCH` lock holds as compaction.
        let mut max_shapes_per_hold = 0usize;
        if keep > 0 && (shape_keys.len() > keep || fam_keys.len() > keep) {
            if shape_keys.len() > keep {
                let mut order: Vec<(f64, u64, Arc<str>)> = Vec::with_capacity(shape_keys.len());
                for chunk in shape_keys.chunks(PUBLISH_BATCH) {
                    let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                    lock_holds += 1;
                    max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
                    for text in chunk {
                        if let Some(shape) = b.shapes.get(text) {
                            order.push((shape.seen(), shape.seq, Arc::clone(text)));
                        }
                    }
                }
                order.sort_by(|a, b| {
                    a.0.partial_cmp(&b.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.1.cmp(&b.1))
                });
                let drop_n = order.len().saturating_sub(keep);
                shape_keys = order.into_iter().skip(drop_n).map(|(_, _, k)| k).collect();
            }
            let named: HashSet<String> = shape_keys.iter().map(|k| family(k)).collect();
            fam_keys.retain(|f| named.contains(&**f));
        }

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut staged = StagedReplace::create(path, ReplaceOptions { mode: 0o644 })?;
        let stream_state = RefCell::new(PublishStreamState {
            lock_holds,
            max_shapes_per_hold,
            rows: 0,
            programs: 0,
            hook,
        });
        let bytes = {
            let mut writer = BufWriter::with_capacity(
                64 * 1024,
                CountingWriter { inner: staged.file_mut(), written: 0 },
            );
            let mut ser = serde_json::Serializer::new(&mut writer);
            let mut doc = ser.serialize_map(Some(5)).map_err(json_io)?;
            doc.serialize_entry("v", &crate::hubcost::BOOK_VERSION).map_err(json_io)?;
            doc.serialize_entry("published_at", &pub_at).map_err(json_io)?;
            doc.serialize_entry("ttl_s", &clean_finite(ttl_s)).map_err(json_io)?;
            doc.serialize_entry(
                "rows",
                &PublishedRowsStream { book: &self.book, keys: &shape_keys, state: &stream_state },
            )
            .map_err(json_io)?;
            doc.serialize_entry(
                "programs",
                &PublishedProgramsStream { book: &self.book, keys: &fam_keys, state: &stream_state },
            )
            .map_err(json_io)?;
            SerializeMap::end(doc).map_err(json_io)?;
            writer.flush()?;
            writer.into_inner().map_err(io::IntoInnerError::into_error)?.written
        };
        let PublishStreamState {
            lock_holds,
            max_shapes_per_hold,
            rows: row_count,
            programs: prog_count,
            ..
        } = stream_state.into_inner();

        let sig = {
            let _write = crate::published::write_guard();
            staged.commit_unsynced()?;
            let delta = book_delta_path(path);
            let _ = fs::remove_file(&delta);
            prune_stale_staged_tmps(path);
            prune_stale_staged_tmps(&delta);
            crate::published::note_book(path, pub_at, Arc::clone(&self.book))
        };
        state.initialized = true;
        state.last_disk_path = Some(path.to_path_buf());
        state.last_disk_at = Some(now);
        state.base_disk_at = Some(now);
        state.base_pub_at = Some(pub_at);
        state.base_size = bytes as u64;
        state.last_disk_sig = sig;
        state.last_rows = row_count;
        state.last_programs = prog_count;
        state.delta_bytes = 0;
        state.delta_lines = 0;
        Ok(PublishStats {
            rows: row_count,
            programs: prog_count,
            lock_holds,
            max_shapes_per_hold,
            bytes,
        })
    }
}

/// Gate-2 memory: after compaction the native ledger keeps only its unfolded suffix — the bytes past the snapshot's
/// `native_offset`, every one a row the book has not folded. The folded prefix is dropped by rewriting the suffix
/// whole under `hub-cost-native.jsonl.lock` (the lock [`append_native_row`] takes), so no append lands mid-rewrite;
/// the new inode makes the next `tail_native` re-read the kept rows from 0 — exactly the unfolded set, so nothing
/// folded counts twice and nothing unfolded is lost. A file whose inode moved since the fold (rotated or replaced)
/// is left alone: its offset means nothing.
fn trim_native_ledger(path: &Path, native: Tail) -> io::Result<()> {
    if native.offset == 0 {
        return Ok(());
    }
    let lock = path.with_file_name(format!("{}.lock", NATIVE_LEDGER));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + NATIVE_LOCK_WAIT, NATIVE_LOCK_STEP)?;
    let Ok((ino, suffix)) = read_from(path, native.offset) else { return Ok(()) };
    if native.ino != Some(ino) {
        return Ok(());
    }
    replace_atomic(path, &suffix, ReplaceOptions { mode: 0o644 }).map_err(|e| io::Error::other(e.to_string()))
}

/// Append one compact JSONL measurement row to `<state_root>/.state/hub-cost-native.jsonl` without fsync, under the
/// ledger's `.lock` so a compaction-time trim never rewrites the file mid-append.
/// Returns `Ok(false)` when `keys` normalizes to empty or neither CPU nor wall is finite.
pub(crate) fn append_native_row(
    state_root: &Path,
    keys: &[Value],
    cpu: Option<f64>,
    wall: Option<f64>,
    rate: Option<f64>,
    now: f64,
) -> io::Result<bool> {
    let cpu = cpu.filter(|v| v.is_finite());
    let wall = wall.filter(|v| v.is_finite());
    if cpu.is_none() && wall.is_none() {
        return Ok(false);
    }
    let normalized: Vec<Value> = keys
        .iter()
        .filter_map(|k| {
            let arr = k.as_array()?;
            if arr.len() < 2 {
                return None;
            }
            Key::parse(k)?;
            if arr.len() >= 3 && !arr[2].is_null() {
                Some(Value::Array(vec![arr[0].clone(), arr[1].clone(), arr[2].clone()]))
            } else {
                Some(Value::Array(vec![arr[0].clone(), arr[1].clone()]))
            }
        })
        .collect();
    if normalized.is_empty() {
        return Ok(false);
    }
    let mut row = Map::new();
    row.insert("k".into(), Value::Array(normalized));
    row.insert("c".into(), cpu.map_or(Value::Null, |v| finite_json(py_round(v, 3))));
    row.insert("w".into(), wall.map_or(Value::Null, |v| finite_json(py_round(v, 3))));
    row.insert("t".into(), finite_json(py_round(now, 1)));
    if let Some(r) = rate.filter(|v| v.is_finite() && *v >= 0.0) {
        row.insert("r".into(), finite_json(py_round(r, 4)));
    }
    let mut bytes = serde_json::to_vec(&Value::Object(row)).map_err(|e| io::Error::other(e.to_string()))?;
    bytes.push(b'\n');
    let dir = state_root.join(".state");
    fs::create_dir_all(&dir)?;
    let path = dir.join(NATIVE_LEDGER);
    let lock = path.with_file_name(format!("{}.lock", NATIVE_LEDGER));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + NATIVE_LOCK_WAIT, NATIVE_LOCK_STEP)?;
    let mut file = open_no_follow(
        &path,
        OpenOptions::new().create(true).append(true).mode(0o644),
        false,
    )?;
    file.write_all(&bytes)?;
    Ok(true)
}
