
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::OnceLock;

use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::record::{cached_commands, coord_write, rtext, Env, CLI_NAMES, EDITS, GIT_OPT_WITH_ARG};
use super::{py_str, truthy};
use fleetd_infra::shell;

const RING_FILE: &str = "working-set.jsonl";
/// `workingset.RING_ROWS`: the rows a trim keeps.
const RING_ROWS: usize = 400;
/// Bounded tail read for `trim_ring` so an oversized ring file cannot OOM the daemon.
const TRIM_TAIL_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// The setting a ring past it is trimmed at.
const TRIM_BYTES_KEY: &str = "workingset.trim_bytes";
/// `workingset.SCAN_CHARS`: how much of the output is searched for ids.
const SCAN_CHARS: usize = 4000;
/// `workingset.PROGS`: fleet's own CLIs, git and cv; the pane hosts' programs, `judge.forge_clis` and the configured
/// assistant call's binary (`assistant.command`) join them in [`progs`].
const BASE_PROGS: &[&str] = &["fleet", "fab", "git", "cv"];
const GIT_SUBVERBS: &[&str] =
    &["worktree", "stash", "remote", "submodule", "notes", "bisect", "sparse-checkout", "reflog", "maintenance"];
const BG_KEYS: &[&str] = &["backgroundTaskId", "taskId", "task_id", "shellId", "monitorId"];
const USAGE: &[&str] = &[
    "unknown verb",
    "unknown subverb",
    "unknown sub-verb",
    "unknown subcommand",
    "unknown flag",
    "unknown option",
    "unknown argument",
    "unknown command",
    "unrecognized argument",
    "unrecognized option",
    "no such option",
    "no such subcommand",
    "no such command",
    "invalid choice",
    "did you mean",
    "is not a git command",
    "is not a gh command",
    "command not found",
    "requires an argument",
    "expected one argument",
];

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `_WORD`: `[a-z][a-z-]{1,23}`.
fn is_word(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=24).contains(&b.len()) && b[0].is_ascii_lowercase() && b[1..].iter().all(|c| c.is_ascii_lowercase() || *c == b'-')
}

/// `_FLAG`: `--?[A-Za-z][A-Za-z0-9-]{0,30}`.
fn is_flag(s: &str) -> bool {
    let rest = s.strip_prefix("--").or_else(|| s.strip_prefix('-')).unwrap_or("");
    let b = rest.as_bytes();
    (1..=31).contains(&b.len()) && b[0].is_ascii_alphabetic() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

fn is_num(s: &str) -> bool {
    (1..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex12(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_safe_id(s: &str) -> bool {
    (4..=40).contains(&s.len()) && s.bytes().all(|b| word_byte(b) || b == b'-')
}

/// `_PATH_BAD`: whitespace or shell punctuation.
fn path_bad(w: &str) -> bool {
    w.chars().any(|c| c.is_whitespace() || "=?&@*\"'`$<>|;{}()[]\\".contains(c))
}

fn expand_home(p: &str, home: Option<&str>) -> String {
    match home.filter(|h| !h.is_empty()) {
        Some(h) if p == "~" => h.to_string(),
        Some(h) if p.starts_with("~/") => format!("{}/{}", h.trim_end_matches('/'), &p[2..]),
        _ => p.to_string(),
    }
}

/// `workingset.sensitive_path`: an env or credential-shaped path, never handed back.
fn sensitive_path(p: &str, home: Option<&str>) -> bool {
    let full = expand_home(p, home).to_lowercase();
    let base = basename(full.trim_end_matches('/'));
    let aws = format!("{}/.aws", expand_home("~", home).to_lowercase().trim_end_matches('/'));
    base.ends_with(".env")
        || base.ends_with(".pem")
        || base.ends_with(".key")
        || base.starts_with(".env")
        || base.starts_with("credentials")
        || full.contains("secret")
        || full == aws
        || full.starts_with(&format!("{aws}/"))
}

/// `workingset._path_word`: an absolute or home-relative path in one word, or none.
fn path_word(w: &str, home: Option<&str>) -> Option<String> {
    let len = w.chars().count();
    if !(w.starts_with('/') || w.starts_with("~/"))
        || !(2..=240).contains(&len)
        || path_bad(w)
        || ["/dev/", "/proc/", "/sys/"].iter().any(|p| w.starts_with(p))
        || sensitive_path(w, home)
    {
        return None;
    }
    let trimmed = w.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() })
}

/// The programs whose spellings are recorded (`workingset._progs`).
fn progs(env: &Env<'_>) -> Vec<String> {
    let mut progs: Vec<String> = BASE_PROGS.iter().map(|p| (*p).to_string()).collect();
    progs.extend(fleetd_seats::host::slots().programs.iter().map(|p| (*p).to_string()));
    progs.extend(env.settings.get("judge.forge_clis").and_then(Value::as_array).into_iter().flatten().map(py_str));
    // `assistant.command`'s binary, so its calls' verbs land in `v` spellings (settle/endturn.rs reads them).
    if let Some(bin) = env
        .settings
        .get("assistant.command")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(|w| basename(w).to_string())
        .filter(|w| !w.is_empty())
    {
        if !progs.iter().any(|p| p == &bin) {
            progs.push(bin);
        }
    }
    progs
}

const ROUTE_ROWS: &str = include_str!("../../../../../ledger/rows.jsonl");

/// `workingset._fleet_verbs`: the second word of every route key (`fleet chat` gives `chat`).
fn fleet_verbs() -> &'static BTreeSet<String> {
    static VERBS: OnceLock<BTreeSet<String>> = OnceLock::new();
    VERBS.get_or_init(|| {
        ROUTE_ROWS
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_string))
            .filter_map(|id| id.strip_prefix("invocation:routes:").and_then(|key| key.split_whitespace().nth(1)).map(str::to_string))
            .collect()
    })
}

/// `workingset.spelling`: `prog verb [subverb] --flag ...` for one argv of a known CLI. Words only while they look like
/// verbs and before the first flag (a fleet or fab verb only when the route table names it); flags by name, a short flag by
/// its letter alone; none past `--`.
fn spelling(argv: &[&str], progs: &[String]) -> Option<String> {
    let prog = basename(argv.first()?);
    if !progs.iter().any(|p| p == prog) {
        return None;
    }
    let (words, rest): (Vec<&str>, &[&str]) = if prog == "git" {
        let mut i = 1;
        let at = loop {
            match argv.get(i) {
                None => return None,
                Some(w) if GIT_OPT_WITH_ARG.contains(w) => i += 2,
                Some(w) if w.starts_with('-') => i += 1,
                Some(_) => break i,
            }
        };
        let sub = argv[at];
        if !is_word(sub) {
            return None;
        }
        let rest = &argv[at + 1..];
        match rest.first() {
            Some(next) if GIT_SUBVERBS.contains(&sub) && is_word(next) => (vec![sub, next], &rest[1..]),
            _ => (vec![sub], rest),
        }
    } else {
        let words: Vec<&str> = argv[1..].iter().take(2).take_while(|w| is_word(w)).copied().collect();
        if words.is_empty() {
            return None;
        }
        let verbs = fleet_verbs();
        if CLI_NAMES.contains(&prog) && !verbs.is_empty() && !verbs.contains(words[0]) {
            return None;
        }
        (words.clone(), &argv[1 + words.len()..])
    };
    let mut flags: Vec<String> = Vec::new();
    for w in rest {
        if *w == "--" {
            break;
        }
        if w.starts_with('-') {
            let mut f = w.split('=').next().unwrap_or(w);
            if !f.starts_with("--") {
                f = &f[..f.char_indices().nth(2).map_or(f.len(), |(i, _)| i)];
            }
            if is_flag(f) && !flags.iter().any(|x| x == f) {
                flags.push(f.to_string());
            }
        }
    }
    let mut out = vec![prog.to_string()];
    out.extend(words.iter().map(|w| (*w).to_string()));
    out.extend(flags.into_iter().take(8));
    Some(out.join(" "))
}

/// `\btask/(\d{1,6})\b`.
fn task_ids(s: &str, out: &mut Vec<String>) {
    let b = s.as_bytes();
    for (at, _) in s.match_indices("task/") {
        if at > 0 && word_byte(b[at - 1]) {
            continue;
        }
        let digits = b[at + 5..].iter().take_while(|c| c.is_ascii_digit()).count();
        let end = at + 5 + digits;
        if (1..=6).contains(&digits) && (end == b.len() || !word_byte(b[end])) {
            out.push(format!("task/{}", &s[at + 5..end]));
        }
    }
}

/// `\brow (?:id )?([0-9a-f]{12})\b`.
fn row_ids(s: &str, out: &mut Vec<String>) {
    let b = s.as_bytes();
    for (at, _) in s.match_indices("row ") {
        if at > 0 && word_byte(b[at - 1]) {
            continue;
        }
        let hit = |from: usize| {
            let cand = s.get(from..from + 12)?;
            (is_hex12(cand) && (from + 12 == b.len() || !word_byte(b[from + 12]))).then(|| cand.to_string())
        };
        let found = if s[at + 4..].starts_with("id ") { hit(at + 7).or_else(|| hit(at + 4)) } else { hit(at + 4) };
        if let Some(id) = found {
            out.push(format!("row {id}"));
        }
    }
}

/// `workingset._ids_from_argv`.
fn argv_ids(argv: &[&str], out: &mut Vec<String>) {
    for w in argv {
        task_ids(w, out);
    }
    if argv.len() < 2 || !CLI_NAMES.contains(&basename(argv[0])) {
        return;
    }
    let pos: Vec<&str> = argv[1..].iter().copied().filter(|w| !w.starts_with('-')).collect();
    if pos.first() == Some(&"task") && pos.len() > 2 && is_num(pos[2]) {
        out.push(format!("task/{}", pos[2]));
    }
    if pos.first() == Some(&"dispatch") {
        out.extend(pos.iter().skip(2).filter(|w| is_hex12(w)).map(|w| format!("row {w}")));
    }
}

/// `workingset._mints`: the argv runs a fleet write verb, whose output names an id worth keeping.
fn mints(argv: &[&str]) -> bool {
    argv.len() >= 3 && CLI_NAMES.contains(&basename(argv[0])) && coord_write(argv[1], Some(argv[2]))
}

/// `_USAGE`: the text reads as a usage error.
fn usage_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    USAGE.iter().any(|p| lower.contains(p)) || lower.split('\n').any(|line| line.trim_start().starts_with("usage:"))
}

/// `_BGID`: `with ID: ([A-Za-z0-9_-]{4,40})`.
fn bg_id(text: &str) -> Option<String> {
    text.match_indices("with ID: ").find_map(|(at, m)| {
        let id: String =
            text[at + m.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(40).collect();
        (id.len() >= 4).then_some(id)
    })
}

/// `_BGOUT`: `Output is being written to: (/[^\s'"]+?\.output)\b`.
fn bg_out(text: &str) -> Option<String> {
    text.match_indices("Output is being written to: ").find_map(|(at, m)| {
        let rest = &text[at + m.len()..];
        if !rest.starts_with('/') {
            return None;
        }
        let run = &rest[..rest.find(|c: char| c.is_whitespace() || c == '\'' || c == '"').unwrap_or(rest.len())];
        run.match_indices(".output").find_map(|(dot, m)| {
            let end = dot + m.len();
            (dot >= 2 && run.as_bytes().get(end).is_none_or(|b| !word_byte(*b))).then(|| run[..end].to_string())
        })
    })
}

fn value_contains_str(v: &Value, needle: &str) -> bool {
    match v {
        Value::String(s) => s.contains(needle),
        Value::Array(items) => items.iter().any(|item| value_contains_str(item, needle)),
        Value::Object(map) => map.values().any(|val| value_contains_str(val, needle)),
        _ => false,
    }
}

fn may_contain_str(payload: &Map<String, Value>, resp: Option<&Value>, failed: bool, needle: &str) -> bool {
    resp.is_some_and(|v| value_contains_str(v, needle))
        || (failed && payload.get("error").is_some_and(|v| value_contains_str(v, needle)))
}

/// `workingset._bg`: (id, kind) when the call started a background task.
fn background(
    tool: &str,
    tin: &Map<String, Value>,
    resp: Option<&Value>,
    payload: &Map<String, Value>,
    failed: bool,
    scan_buf: &mut Option<String>,
    rtext_cache: &mut Option<String>,
) -> Option<(String, &'static str)> {
    let kind = match tool {
        "Monitor" => "monitor",
        "Agent" | "Task" => "agent",
        _ => "bash",
    };
    if kind == "agent" && !tin.get("run_in_background").is_some_and(truthy) {
        return None;
    }
    if kind == "bash" && tool != "Bash" {
        return None;
    }
    if let Some(Value::Object(map)) = resp {
        let agent: &[&str] = if kind == "agent" { &["agentId"] } else { &[] };
        for k in BG_KEYS.iter().chain(agent) {
            if let Some(Value::String(v)) = map.get(*k) {
                if is_safe_id(v) {
                    return Some((v.clone(), kind));
                }
            }
        }
    }
    if !may_contain_str(payload, resp, failed, "with ID: ") {
        return None;
    }
    let text = scan_buf.get_or_insert_with(|| {
        let full = rtext_cache.get_or_insert_with(|| rtext(payload, resp, failed));
        full.chars().take(SCAN_CHARS).collect()
    });
    bg_id(text).map(|id| (id, kind))
}

fn load_scan<'a>(
    buf: &'a mut Option<String>,
    rc: &mut Option<String>,
    payload: &Map<String, Value>,
    resp: Option<&Value>,
    failed: bool,
) -> &'a str {
    buf.get_or_insert_with(|| {
        let full = rc.get_or_insert_with(|| rtext(payload, resp, failed));
        full.chars().take(SCAN_CHARS).collect()
    })
    .as_str()
}

/// `_RESOLUTION`: the response reads as the program itself failing to resolve or run, never a plain nonzero exit —
/// the case an end-of-turn `seam` hint names (`bad` carries the argv[0] basename only then).
const RESOLUTION: &[&str] = &[
    "command not found",
    "no such file or directory",
    "cannot execute",
    "exec format error",
    "permission denied",
];

fn resolution_failed(text: &str) -> bool {
    let lower = text.to_lowercase();
    RESOLUTION.iter().any(|p| lower.contains(p))
}

/// `workingset._sym`: the identifier an edit or a grep centered on, so a later reader can name it without the call's
/// text. An edit's symbol is keyword-anchored in its new text (`fn name`, `def name`, ...); a grep's is a
/// symbol-shaped pattern. Never a path, a value or free text: bounded, identifier characters only.
fn call_symbol(tool: &str, tin: &Map<String, Value>) -> Option<String> {
    const KEYWORDS: &[&str] = &[
        "fn ", "def ", "func ", "function ", "class ", "struct ", "enum ", "interface ", "trait ", "type ", "impl ",
    ];
    let ident = |s: &str| -> Option<String> {
        let b = s.as_bytes();
        if !(3..=64).contains(&b.len())
            || !b[0].is_ascii_alphabetic() && b[0] != b'_'
            || !b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b':' | b'.'))
        {
            return None;
        }
        Some(s.to_string())
    };
    if tool == "Grep" {
        return tin.get("pattern").and_then(Value::as_str).and_then(ident);
    }
    if !EDITS.contains(&tool) {
        return None;
    }
    let mut texts: Vec<&str> = Vec::new();
    for k in ["new_string", "content", "new_source"] {
        if let Some(s) = tin.get(k).and_then(Value::as_str) {
            texts.push(s);
        }
    }
    if let Some(edits) = tin.get("edits").and_then(Value::as_array) {
        texts.extend(edits.iter().filter_map(|e| e.get("new_string").and_then(Value::as_str)).take(2));
    }
    for text in texts {
        let head: String = text.chars().take(800).collect();
        // ASCII-only lower keeps byte offsets identical to `head` (a full lowercase can change lengths).
        let lower = head.to_ascii_lowercase();
        for kw in KEYWORDS {
            for (at, _) in lower.match_indices(kw) {
                let rest = &head[at + kw.len()..];
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':' || *c == '.')
                    .collect();
                if let Some(sym) = ident(&name) {
                    return Some(sym);
                }
            }
        }
    }
    None
}

fn texts(items: &[String], n: usize) -> PyJson {
    PyJson::Array(items.iter().take(n).map(|s| PyJson::str(s)).collect())
}

/// `workingset.row`: one ring row for a main-thread call. Pure: reads the call only.
#[allow(clippy::too_many_arguments)]
fn row(
    env: &Env<'_>,
    tool: &str,
    tin: &Map<String, Value>,
    resp: Option<&Value>,
    payload: &Map<String, Value>,
    failed: bool,
    cmd: &str,
    cmd_cache: &mut Option<Vec<shell::Command>>,
    rtext_cache: &mut Option<String>,
) -> PyJson {
    let ts = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
    let mut r = PyJson::obj([
        ("ts", PyJson::int(ts)),
        ("t", PyJson::Str(tool.chars().take(40).collect())),
        ("ok", PyJson::int(i64::from(!failed))),
    ]);
    let home = env.resolved_home();
    let home = home.as_deref();
    let (mut paths, mut ids, mut spells) = (Vec::new(), Vec::new(), Vec::new());
    for k in ["file_path", "notebook_path", "path"] {
        if let Some(p) = tin.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).and_then(|v| path_word(v, home)) {
            paths.push(p);
        }
    }
    let mut minted = false;
    let mut last_prog: Option<String> = None;
    if tool == "Bash" && !cmd.is_empty() {
        let progs = progs(env);
        for c in cached_commands(env, cmd, cmd_cache) {
            let argv: Vec<&str> = c.words.iter().map(|w| w.text.as_str()).collect();
            if argv.is_empty() {
                continue;
            }
            last_prog = argv.first().map(|w| basename(w).to_string());
            if let Some(s) = spelling(&argv, &progs).filter(|s| !spells.contains(s)) {
                spells.push(s);
            }
            argv_ids(&argv, &mut ids);
            minted = minted || mints(&argv);
            for w in &argv[1..] {
                if let Some(p) = path_word(w, home).filter(|p| !paths.contains(p)) {
                    paths.push(p);
                }
            }
        }
    }
    let mut scan_buf: Option<String> = None;
    if minted && !failed {
        let text = load_scan(&mut scan_buf, rtext_cache, payload, resp, failed);
        task_ids(text, &mut ids);
        row_ids(text, &mut ids);
    }
    if !paths.is_empty() {
        r.set("p", texts(&paths, 4));
        if EDITS.contains(&tool) && !failed {
            r.set("e", PyJson::int(1));
        }
    }
    // The symbol the call centered on (an edit's new declaration, a grep's pattern) and, for a Bash call whose
    // program itself failed to resolve, that program's basename — the two facts an end-of-turn hint names.
    if let Some(sym) = call_symbol(tool, tin) {
        r.set("sym", PyJson::Str(sym));
    }
    if failed && tool == "Bash" {
        if let Some(prog) = last_prog {
            let text = load_scan(&mut scan_buf, rtext_cache, payload, resp, failed);
            if resolution_failed(text) {
                r.set("bad", PyJson::Str(prog.chars().take(40).collect()));
            }
        }
    }
    if !spells.is_empty() {
        r.set("v", texts(&spells, 4));
        if failed {
            let text = load_scan(&mut scan_buf, rtext_cache, payload, resp, failed);
            if usage_error(text) {
                // The spelling the error names; one alone is the culprit by elimination.
                let named: Vec<String> = spells
                    .iter()
                    .filter(|s| s.split_whitespace().skip(1).any(|w| w.len() > 2 && text.contains(w)))
                    .cloned()
                    .collect();
                let bad = if !named.is_empty() {
                    named
                } else if spells.len() == 1 {
                    spells.clone()
                } else {
                    Vec::new()
                };
                if !bad.is_empty() {
                    r.set("x", texts(&bad, 4));
                }
            }
        }
    }
    let mut uniq: Vec<String> = Vec::new();
    for id in ids {
        if !uniq.contains(&id) {
            uniq.push(id);
        }
    }
    if !uniq.is_empty() {
        r.set("id", texts(&uniq, 6));
    }
    if let Some((bg, kind)) = background(tool, tin, resp, payload, failed, &mut scan_buf, rtext_cache) {
        r.set("bg", PyJson::Str(bg));
        r.set("bk", PyJson::str(kind));
        if may_contain_str(payload, resp, failed, "Output is being written to: ") {
            let text = load_scan(&mut scan_buf, rtext_cache, payload, resp, failed);
            if let Some(out) = bg_out(text).filter(|o| path_word(o, home).is_some()) {
                r.set("bo", PyJson::Str(out));
            }
        }
    }
    r
}

/// `workingset.note`: append the call's row; trim the ring to its newest rows once it grows past the setting.
#[allow(clippy::too_many_arguments)]
pub(super) fn note(
    env: &Env<'_>,
    sd: &Path,
    tool: &str,
    tin: &Map<String, Value>,
    resp: Option<&Value>,
    payload: &Map<String, Value>,
    failed: bool,
    cmd: &str,
    cmd_cache: &mut Option<Vec<shell::Command>>,
    rtext_cache: &mut Option<String>,
) {
    let line = format!(
        "{}\n",
        pyjson::dumps(&row(env, tool, tin, resp, payload, failed, cmd, cmd_cache, rtext_cache))
    );
    if fs::create_dir_all(sd).is_err() {
        return;
    }
    let path = sd.join(RING_FILE);
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    let Ok(mut f) = fleetd_infra::fs::open_no_follow(&path, &mut opts, true) else {
        return;
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) || f.write_all(line.as_bytes()).is_err() {
        return;
    }
    let size = f.seek(SeekFrom::End(0)).unwrap_or(0);
    let trim = env.settings.get(TRIM_BYTES_KEY).and_then(Value::as_u64);
    if trim.is_some_and(|trim| size > trim) {
        trim_ring(&path);
    }
}

/// `workingset.trim`: keep the newest `RING_ROWS` rows.
fn trim_ring(path: &Path) {
    let Ok((bytes, cut)) = fleetd_infra::fs::read_no_follow(path, TRIM_TAIL_MAX_BYTES, true) else {
        return;
    };
    let slice = if cut {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => &bytes[nl + 1..],
            None => return,
        }
    } else {
        &bytes
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let keep = lines[lines.len().saturating_sub(RING_ROWS)..].concat();
    let _ = super::atomic_write_no_sync(path, keep.as_bytes(), 0o644);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spelling_keeps_verbs_and_flag_names_and_drops_values_and_unknown_fleet_verbs() {
        let progs: Vec<String> = ["fleet", "git"].iter().map(|p| (*p).to_string()).collect();
        assert!(fleet_verbs().contains("chat"), "the route table reads");
        let spell = |argv: &[&str]| spelling(argv, &progs);
        assert_eq!(spell(&["fleet", "chat", "post", "--room=x", "hello"]).as_deref(), Some("fleet chat post --room"));
        assert_eq!(spell(&["git", "-C", "/tmp", "commit", "-mTEXT"]).as_deref(), Some("git commit -m"));
        assert_eq!(spell(&["fleet", "chta", "post"]), None, "a verb the route table does not name is a typo");
        assert_eq!(spell(&["ls", "-la"]), None);
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn note_does_not_hang_on_fifo() {
        let dir = std::env::temp_dir().join(format!("g5-workingset-w4-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join(RING_FILE);
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let (tx, rx) = mpsc::channel();
        let d_bg = dir.clone();
        let handle = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &d_bg, state_root: &d_bg, settings: &settings, home: None };
            let tin = Map::new();
            let payload = Map::new();
            let mut cmd_cache = None;
            let mut rtext_cache = None;
            note(&env, &d_bg, "Read", &tin, None, &payload, false, "", &mut cmd_cache, &mut rtext_cache);
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(()) => {
                handle.join().unwrap();
                let _ = fs::remove_dir_all(&dir);
            }
            Err(_) => {
                let _unblock = OpenOptions::new().read(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("workingset::note blocked on a FIFO");
            }
        }
    }

    #[test]
    fn trim_ring_reads_bounded_tail_instead_of_entire_oversized_ring() {
        let dir = std::env::temp_dir().join(format!("g5-workingset-w4-trim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ring = dir.join(RING_FILE);
        let pad = "p".repeat(1200);
        let mut content = String::with_capacity(6 * 1024 * 1024);
        for i in 0..4200usize {
            let line = json!({ "ts": i, "t": "Read", "ok": 1, "pad": pad }).to_string();
            content.push_str(&line);
            content.push('\n');
        }
        fs::write(&ring, content.as_bytes()).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        trim_ring(&ring);
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);

        let kept = fs::read_to_string(&ring).unwrap();
        let kept_lines: Vec<&str> = kept.lines().collect();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            delta < 3 * 1024 * 1024,
            "trim_ring read {delta}B from a 5+ MiB ring instead of a bounded tail"
        );
        assert_eq!(kept_lines.len(), RING_ROWS);
        let last: Value = serde_json::from_str(kept_lines.last().unwrap()).unwrap();
        assert_eq!(last["ts"], json!(4199));
    }
}
