
use super::hostbinding;
use super::products::Product;
use super::products_write::{RevertOpts, SetOpts, WordEdit, WriteResult};
use super::scoped::{self, Scope};
use super::val::{self, Value};

pub const BY_FAMILY: &str = scoped::BY_FAMILY;

/// Outcome of a CLI write (`set` / `revert`).
pub enum CliWriteOutcome {
    Wrote {
        rc: i64,
        out: Vec<String>,
        err: Vec<String>,
    },
    Unchanged(String),
    AdmitDenied(String),
}

pub fn asks_help(argv: &[String]) -> bool {
    fleetd_infra::argv::asks_help(argv) || argv.first().map(String::as_str) == Some("help")
}

/// Read-only CLI dispatch (`settings.cli_read`).
pub fn cli_read(product: &Product, argv: &[String], who: &str) -> (i64, Vec<String>, Vec<String>) {
    match run(product, argv, who, None, None) {
        CliWriteOutcome::Wrote { rc, out, err } => (rc, out, err),
        CliWriteOutcome::Unchanged(line) => (0, vec![line], vec![]),
        CliWriteOutcome::AdmitDenied(why) => (1, vec![], vec![why]),
    }
}

pub type AdmitFn<'a> = &'a dyn Fn(&str) -> Result<(), String>;

/// Mutating CLI dispatch (`settings.cli_write`).
pub fn cli_write(
    product: &Product,
    argv: &[String],
    who: &str,
    admit: AdmitFn<'_>,
    scope: Option<&Scope>,
) -> CliWriteOutcome {
    run(product, argv, who, Some(admit), scope)
}

fn retired_subcommand(sub: &str) -> Option<&'static str> {
    match sub {
        "add-key" => Some(
            "a new key goes in this release's catalog (type, default, min and max or choices, doc) in the change that reads it; legacy settings.d files are no longer written",
        ),
        "partition" => Some(
            "nothing to partition: this release's catalogs give each key one owner, and `fleet settings diff` names a fab key in fleet's override as IGNORED",
        ),
        _ => None,
    }
}

fn wrote_ok(out: Vec<String>) -> CliWriteOutcome {
    CliWriteOutcome::Wrote { rc: 0, out, err: vec![] }
}

fn wrote_err(rc: i64, msg: String) -> CliWriteOutcome {
    CliWriteOutcome::Wrote { rc, out: vec![], err: vec![msg] }
}

fn tuple_err(rc: i64, msg: String) -> (i64, Vec<String>, Vec<String>) {
    (rc, vec![], vec![msg])
}

fn from_tuple((rc, out, err): (i64, Vec<String>, Vec<String>)) -> CliWriteOutcome {
    CliWriteOutcome::Wrote { rc, out, err }
}

fn unknown_arg_err(product: &Product, sub: &str, arg: &str) -> (i64, Vec<String>, Vec<String>) {
    tuple_err(2, format!("{} settings {sub}: unknown arg '{arg}' ({})", product.name, product.usage))
}

fn unknown_key_err(product: &Product, sub: &str, key: &str) -> (i64, Vec<String>, Vec<String>) {
    tuple_err(1, format!("{} settings {sub}: {}", product.name, unknown_key_detail(product, key)))
}

fn refused_out(product: &Product, sub: &str, why: &str) -> CliWriteOutcome {
    CliWriteOutcome::Wrote {
        rc: 1,
        out: vec![format!("{} settings {sub}: REFUSED; nothing written: {why}", product.name)],
        err: vec![],
    }
}

fn unknown_key_detail(product: &Product, key: &str) -> String {
    let why = match product.cat.retired_why(key) {
        Some(w) => format!("retired: {w}"),
        None => format!("{} settings explain lists them", product.name),
    };
    format!("{key} is not a settings key ({why})")
}

fn unknown_arg_in(tail: &[String]) -> Option<&str> {
    tail.iter()
        .enumerate()
        .find(|(i, a)| a.starts_with('-') || *i >= 1)
        .map(|(_, a)| a.as_str())
}

fn run(
    product: &Product,
    argv: &[String],
    who: &str,
    writes: Option<AdmitFn<'_>>,
    scope: Option<&Scope>,
) -> CliWriteOutcome {
    if asks_help(argv) {
        return wrote_ok(vec![product.usage.to_string()]);
    }
    let sub = argv.first().map_or("get", String::as_str);
    let mut tail: Vec<String> = argv.iter().skip(1).cloned().collect();

    if (sub == "set" || sub == "revert") && writes.is_none() {
        return wrote_err(2, format!("{} settings {sub}: a write, not served on a read path", product.name));
    }

    // Extract `--project P` if present
    let (project, proj_err) = extract_project(product, &mut tail);
    if let Some(why) = proj_err {
        return wrote_err(2, format!("{} settings {sub}: {why}", product.name));
    }
    if project.is_some() && !matches!(sub, "get" | "set" | "revert") {
        return wrote_err(2, format!("{} settings {sub}: --project is read by get, set and revert only", product.name));
    }

    if let Some(said) = retired_subcommand(sub) {
        return wrote_err(2, format!("{} settings {sub}: {said}", product.name));
    }

    match sub {
        "diff" => match tail.first() {
            Some(first) => from_tuple(unknown_arg_err(product, "diff", first)),
            None => wrote_ok(product.diff_lines()),
        },
        "search" => from_tuple(run_search(product, &tail)),
        "history" => from_tuple(run_history(product, &tail)),
        "stale" => from_tuple(run_stale(product, &tail)),
        "get" => from_tuple(run_get(product, &tail, project.as_deref())),
        "explain" => from_tuple(run_explain(product, &tail)),
        "set" => run_set(product, &tail, project.as_deref(), who, writes.unwrap(), scope),
        "revert" => run_revert(product, &tail, project.as_deref(), who, writes.unwrap()),
        _ => wrote_err(2, format!("{} settings: unknown subverb '{sub}' ({})", product.name, product.usage)),
    }
}

fn extract_project(product: &Product, tail: &mut Vec<String>) -> (Option<String>, Option<String>) {
    let mut found: Option<String> = None;
    let mut i = 0;
    while i < tail.len() {
        let inline = tail[i].strip_prefix("--project=").map(str::to_string);
        if tail[i] != "--project" && inline.is_none() {
            i += 1;
            continue;
        }
        if product.name != "fab" {
            return (None, Some(format!("product '{}' has no --project", product.name)));
        }
        if found.is_some() {
            return (None, Some("--project may appear only once".to_string()));
        }
        if let Some(val_s) = inline {
            tail.remove(i);
            found = Some(val_s);
        } else {
            if i + 1 >= tail.len() {
                return (None, Some("--project needs a value".to_string()));
            }
            found = Some(tail[i + 1].clone());
            tail.drain(i..i + 2);
        }
    }
    (found, None)
}

fn run_get(product: &Product, tail: &[String], project: Option<&str>) -> (i64, Vec<String>, Vec<String>) {
    if let Some(junk) = unknown_arg_in(tail) {
        return unknown_arg_err(product, "get", junk);
    }
    let Some(key) = tail.first() else {
        let lines = product
            .entries(project)
            .into_iter()
            .map(|(k, v, src)| format!("{k} = {} ({src})", val::repr_py(&v)))
            .collect();
        return (0, lines, vec![]);
    };
    let Some((v, src)) = product.lookup(key, project) else {
        return unknown_key_err(product, "get", key);
    };
    let canon = product.cat.resolve_key(key).unwrap_or(key);
    (0, vec![format!("{canon} = {} ({src})", val::repr_py(&v))], vec![])
}

fn run_explain(product: &Product, tail: &[String]) -> (i64, Vec<String>, Vec<String>) {
    if let Some(junk) = unknown_arg_in(tail) {
        return unknown_arg_err(product, "explain", junk);
    }
    let Some(key) = tail.first() else {
        let lines = product
            .cat
            .keys
            .iter()
            .map(|(k, entry)| {
                let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
                let def = val::repr_py(entry.get("default").unwrap_or(&Value::Null));
                let doc = entry.get("doc").and_then(Value::as_str).and_then(|s| s.lines().next()).unwrap_or("");
                if doc.is_empty() { format!("{k}: type {kind}, default {def}") } else { format!("{k}: type {kind}, default {def} — {doc}") }
            })
            .collect();
        return (0, lines, vec![]);
    };
    let host = hostbinding::Host::live();
    match product.explain_lines(key, &host) {
        Some(lines) => (0, lines, vec![]),
        None => unknown_key_err(product, "explain", key),
    }
}

fn search_limits(product: &Product) -> (usize, usize) {
    let int_setting = |key: &str, default: usize, min: usize, max: usize| -> usize {
        product
            .lookup(key, None)
            .and_then(|(v, _)| val::as_i64(&v))
            .and_then(|n| usize::try_from(n).ok())
            .map(|n| n.clamp(min, max))
            .unwrap_or(default)
    };
    (
        int_setting("settings.search_doc_chars", 100, 20, 2000),
        int_setting("settings.search_partial_keys", 8, 1, 200),
    )
}

/// First sentence on one line. A dot inside a key such as `settings.search_doc_chars` is not a stop.
fn search_doc_line(doc: &str, width: usize) -> String {
    let mut one = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(end) = one.find(". ") {
        one.truncate(end + 1);
    }
    if one.chars().count() <= width {
        one
    } else {
        format!("{}...", one.chars().take(width - 3).collect::<String>().trim_end())
    }
}

fn run_search(product: &Product, tail: &[String]) -> (i64, Vec<String>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let needles: Vec<_> = tail.iter().map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty() && seen.insert(w.clone())).collect();
    if needles.is_empty() {
        return tuple_err(
            2,
            format!(
                "{} settings search: name one or more search words ({})",
                product.name, product.usage
            ),
        );
    }
    let (width, cap) = search_limits(product);
    let mut ranked = Vec::new();
    for (key, entry) in &product.cat.keys {
        let doc = entry.get("doc").and_then(Value::as_str).unwrap_or("");
        let name = key.to_lowercase();
        let description = doc.to_lowercase();
        let mut held = Vec::new();
        let mut by_name = 0;
        for word in &needles {
            let named = name.contains(word.as_str());
            if named || description.contains(word.as_str()) {
                by_name += usize::from(named);
                held.push(word.as_str());
            }
        }
        if !held.is_empty() {
            ranked.push((held, by_name, key, entry, doc));
        }
    }
    // Prefer more matched words, then more in the key itself. Only render rows that survive selection.
    ranked.sort_unstable_by_key(|(held, named, key, _, _)| {
        (std::cmp::Reverse((held.len(), *named)), *key)
    });
    if ranked.first().is_some_and(|hit| hit.0.len() == needles.len()) {
        ranked.retain(|hit| hit.0.len() == needles.len());
    } else {
        ranked.truncate(cap);
    }
    let mut out = Vec::with_capacity(ranked.len());
    for (held, _, key, entry, doc) in ranked {
        let def = entry.get("default").unwrap_or(&Value::Null);
        let mut line = format!("{key} (default {}) — {}", val::repr_py(def), search_doc_line(doc, width));
        if held.len() < needles.len() {
            line.push_str(&format!("  [{} of {}: {}]", held.len(), needles.len(), held.join(", ")));
        }
        out.push(line);
    }
    if out.is_empty() {
        return tuple_err(
            1,
            format!("{} settings search: no keys match {}", product.name, tail.join(" ")),
        );
    }
    (0, out, vec![])
}

/// `settings stale [--days N]` (stale.rs): N a whole number of days, one or more.
fn run_stale(product: &Product, tail: &[String]) -> (i64, Vec<String>, Vec<String>) {
    let bad = |what: &str| tuple_err(2, format!("{} settings stale: {what} ({})", product.name, product.usage));
    let days = match tail {
        [] => None,
        [flag, n] if flag == "--days" => match n.parse::<u32>() {
            Ok(d) if d > 0 => Some(f64::from(d)),
            _ => return bad("--days wants a whole number of days, one or more"),
        },
        [a, ..] => return bad(&format!("unknown arg '{a}'")),
    };
    (0, product.stale_lines(days, Product::now_secs()), vec![])
}

fn run_history(product: &Product, tail: &[String]) -> (i64, Vec<String>, Vec<String>) {
    let bad_last = || tuple_err(2, format!("{} settings history: --last needs a positive integer", product.name));
    let mut key: Option<String> = None;
    let mut last: Option<usize> = None;
    let mut i = 0;
    while i < tail.len() {
        match take_flag_if(tail, &mut i, "--last", true) {
            Err(_) => return bad_last(),
            Ok(Some(raw)) => match raw.parse::<usize>() {
                Ok(n) if n > 0 => last = Some(n),
                _ => return bad_last(),
            },
            Ok(None) if tail[i].starts_with('-') || key.is_some() => {
                return unknown_arg_err(product, "history", &tail[i]);
            }
            Ok(None) => {
                key = Some(tail[i].clone());
                i += 1;
            }
        }
    }
    (0, product.history_lines(key.as_deref(), last), vec![])
}

#[derive(Default)]
struct ParsedWriteFlags {
    operands: Vec<String>,
    because: String,
    until: Option<String>,
    add: Vec<String>,
    drop: Vec<String>,
    held_by: Option<String>,
    accept_loss: Option<String>,
    empty: bool,
    pin: bool,
    all: bool,
}

fn take_flag_if(
    tail: &[String],
    i: &mut usize,
    flag: &str,
    enabled: bool,
) -> Result<Option<String>, String> {
    if !enabled {
        return Ok(None);
    }
    let arg = &tail[*i];
    if arg == flag {
        if *i + 1 >= tail.len() {
            return Err(format!("{flag} needs a value"));
        }
        let v = tail[*i + 1].clone();
        *i += 2;
        return Ok(Some(v));
    }
    if let Some(rest) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        *i += 1;
        return Ok(Some(rest.to_string()));
    }
    Ok(None)
}

fn parse_write_flags(
    product: &Product,
    sub: &str,
    tail: &[String],
    allow_all: bool,
) -> Result<ParsedWriteFlags, String> {
    let mut out = ParsedWriteFlags::default();
    let is_set = sub == "set";
    let mut i = 0;
    while i < tail.len() {
        let arg = &tail[i];
        if let Some(v) = take_flag_if(tail, &mut i, "--because", true)? {
            out.because = v;
        } else if let Some(v) = take_flag_if(tail, &mut i, "--until", is_set)? {
            out.until = Some(v);
        } else if let Some(v) = take_flag_if(tail, &mut i, "--add", is_set)? {
            out.add.push(v);
        } else if let Some(v) = take_flag_if(tail, &mut i, "--drop", is_set)? {
            out.drop.push(v);
        } else if let Some(v) = take_flag_if(tail, &mut i, "--held-by", true)? {
            out.held_by = Some(v);
        } else if let Some(v) = take_flag_if(tail, &mut i, "--accept-loss", true)? {
            out.accept_loss = Some(v);
        } else if take_flag_if(tail, &mut i, "--owner-said", true)?.is_some() {
            // accepted and ignored
        } else if arg == "--empty" && is_set {
            out.empty = true;
            i += 1;
        } else if arg == "--pin" && is_set {
            out.pin = true;
            i += 1;
        } else if arg == "--all" && allow_all {
            out.all = true;
            i += 1;
        } else if arg.starts_with("--") {
            return Err(format!("unknown flag '{arg}' ({})", product.usage));
        } else {
            out.operands.push(arg.clone());
            i += 1;
        }
    }
    if out.held_by.is_some() && out.accept_loss.is_some() {
        return Err(format!(
            "{} settings {sub}: name --held-by or --accept-loss, not both",
            product.name
        ));
    }
    Ok(out)
}

fn run_set(
    product: &Product,
    tail: &[String],
    project: Option<&str>,
    who: &str,
    admit: &dyn Fn(&str) -> Result<(), String>,
    scope: Option<&Scope>,
) -> CliWriteOutcome {
    let parsed = match parse_write_flags(product, "set", tail, false) {
        Ok(p) => p,
        Err(why) => return wrote_err(2, format!("{} settings set: {why}", product.name)),
    };
    let mut opts = SetOpts {
        project,
        because: &parsed.because,
        until: None,
        pin: parsed.pin,
        follow_default: true,
        refuse_clear: !parsed.empty,
        expected_version: None,
        held_by: parsed.held_by.as_deref(),
        accept_loss: parsed.accept_loss.as_deref(),
        scope,
        drop_name: None,
        word_edit: None,
        ends_elsewhere: false,
    };
    if !parsed.add.is_empty() || !parsed.drop.is_empty() {
        let [key] = parsed.operands.as_slice() else {
            return wrote_err(2, format!("{} settings set: --add and --drop name KEY and no VALUE ({})", product.name, product.usage));
        };
        if parsed.empty || [&parsed.add, &parsed.drop].iter().any(|ws| ws.iter().any(|w| w.trim().is_empty())) {
            return wrote_err(2, format!("{} settings set: --add and --drop each name one word, never an empty one", product.name));
        }
        let Some(canon) = product.cat.resolve_key(key) else {
            return refused_out(product, "set", &unknown_key_detail(product, key));
        };
        // A bare NAME dropped from subagent_cap.by_family takes out NAME's word, whatever its count (scoped writers too).
        if let ([], [name]) = (parsed.add.as_slice(), parsed.drop.as_slice()) {
            if canon == BY_FAMILY && !name.contains('=') {
                if parsed.until.is_some() {
                    return wrote_err(2, format!("{} settings set: --drop NAME on {BY_FAMILY} takes no --until", product.name));
                }
                opts.drop_name = Some(name.as_str());
                opts.refuse_clear = false;
                return finish_write(product, "set", product.set_key(BY_FAMILY, Value::Array(vec![]), who, &opts, admit));
            }
        }
        opts.word_edit = Some(WordEdit { add: &parsed.add, drop: &parsed.drop });
        opts.until = parsed.until.as_deref();
        opts.refuse_clear = false;
        return finish_write(product, "set", product.set_key(canon, Value::Array(vec![]), who, &opts, admit));
    }

    let (key, raw_val) = if parsed.empty && parsed.operands.len() == 1 {
        (parsed.operands[0].as_str(), "")
    } else if parsed.operands.len() == 2 {
        (parsed.operands[0].as_str(), parsed.operands[1].as_str())
    } else {
        return wrote_err(2, format!("{} settings set: name KEY and VALUE ({})", product.name, product.usage));
    };

    let Some(canon) = product.cat.resolve_key(key) else {
        return refused_out(product, "set", &unknown_key_detail(product, key));
    };

    let entry = product.cat.entry(canon).unwrap();
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("text");
    let value = parse_cli_value(kind, raw_val, parsed.empty);
    opts.until = parsed.until.as_deref();
    let res = product.set_key(canon, value, who, &opts, admit);
    let res = match res {
        WriteResult::AdmitDenied(why)
            if scope.is_some() && scoped::SCOPED_KEYS.contains(&canon) =>
        {
            WriteResult::AdmitDenied(format!(
                "{why} For CLI input use comma form {who}=9,ROSTER_SEAT=4, not list-form text."
            ))
        }
        other => other,
    };
    finish_write(product, "set", res)
}

fn run_revert(
    product: &Product,
    tail: &[String],
    project: Option<&str>,
    who: &str,
    admit: &dyn Fn(&str) -> Result<(), String>,
) -> CliWriteOutcome {
    let parsed = match parse_write_flags(product, "revert", tail, true) {
        Ok(p) => p,
        Err(why) => return wrote_err(2, format!("{} settings revert: {why}", product.name)),
    };
    if parsed.all == !parsed.operands.is_empty() {
        let extra = if parsed.operands.is_empty() { "" } else { ", not both" };
        return wrote_err(
            2,
            format!(
                "{} settings revert: name KEY or --all{extra} ({})",
                product.name, product.usage
            ),
        );
    }
    let opts = RevertOpts {
        project,
        because: &parsed.because,
        expected_version: None,
        held_by: parsed.held_by.as_deref(),
        accept_loss: parsed.accept_loss.as_deref(),
        ..RevertOpts::default()
    };
    let keys = (!parsed.all).then_some(parsed.operands.as_slice());
    finish_write(
        product,
        "revert",
        product.revert_keys(keys, parsed.all, who, &opts, admit),
    )
}

fn finish_write(product: &Product, sub: &str, res: WriteResult) -> CliWriteOutcome {
    match res {
        WriteResult::Wrote { rc, out, err, .. } => CliWriteOutcome::Wrote { rc, out, err },
        WriteResult::Unchanged(line) => CliWriteOutcome::Unchanged(line),
        WriteResult::Refused(why) => refused_out(product, sub, &why),
        WriteResult::VersionConflict => refused_out(product, sub, "version conflict"),
        WriteResult::AdmitDenied(why) => CliWriteOutcome::AdmitDenied(why),
        WriteResult::UnknownKey(k) => refused_out(product, sub, &unknown_key_detail(product, &k)),
    }
}

/// A value as the verb takes it (text), in its key's catalog type; text that does not read as that type stays text, for
/// the catalog to refuse by name. The owner door's form takes the same text.
pub fn parse_cli_value(kind: &str, raw: &str, empty: bool) -> Value {
    let t = raw.trim();
    match kind {
        "int" => {
            if t.parse::<i64>().is_ok() {
                Value::Int(t.to_string())
            } else {
                val::loads_strict(t).unwrap_or_else(|_| Value::Str(raw.to_string()))
            }
        }
        "number" => {
            if t.parse::<i64>().is_ok() {
                Value::Int(t.to_string())
            } else if let Some(f) = t.parse::<f64>().ok().filter(|f| f.is_finite()) {
                Value::Float(f)
            } else {
                Value::Str(raw.to_string())
            }
        }
        "bool" => match t.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Value::Bool(true),
            "false" | "0" | "no" | "off" => Value::Bool(false),
            _ => Value::Str(raw.to_string()),
        },
        "text" | "choice" => Value::Str(if empty { String::new() } else { raw.to_string() }),
        "words" => {
            if empty || t.is_empty() {
                return Value::Array(vec![]);
            }
            if t.starts_with('[') {
                if let Ok(v @ Value::Array(_)) = val::loads_strict(t) {
                    return v;
                }
            }
            let parts: Vec<Value> = if t.contains(',') {
                t.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| Value::Str(s.to_string())).collect()
            } else {
                t.split_whitespace().map(|s| Value::Str(s.to_string())).collect()
            };
            Value::Array(parts)
        }
        "ranks" => {
            if let Ok(v @ Value::Object(_)) = val::loads_strict(t) {
                return v;
            }
            let pairs: Vec<(String, Value)> = t
                .split(',')
                .filter_map(|part| {
                    let (k, v) = part.trim().split_once('=')?;
                    let vs = v.trim();
                    let val_v = if vs.parse::<i64>().is_ok() { Value::Int(vs.to_string()) } else { Value::Str(vs.to_string()) };
                    Some((k.trim().to_string(), val_v))
                })
                .collect();
            if pairs.is_empty() { Value::Str(raw.to_string()) } else { Value::Object(pairs) }
        }
        _ => Value::Str(raw.to_string()),
    }
}
