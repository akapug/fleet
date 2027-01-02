
use super::choices;
use super::hostbinding;
use super::products::{until_of, Product};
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

/// Extract `--project P` / `--project=P` from a CLI `argv` for project-scoped authority checks.
pub(crate) fn project_flag(argv: &[String]) -> Option<String> {
    let mut i = 0;
    while i < argv.len() {
        if let Some(v) = argv[i].strip_prefix("--project=") {
            return (!v.is_empty()).then(|| v.to_owned());
        }
        if argv[i] == "--project" && i + 1 < argv.len() {
            let v = &argv[i + 1];
            return (!v.is_empty()).then(|| v.clone());
        }
        i += 1;
    }
    None
}

/// Read-only CLI dispatch (`settings.cli_read`).
pub fn cli_read(product: &Product, argv: &[String], who: &str) -> (i64, Vec<String>, Vec<String>) {
    match run(product, argv, who, None, None, None, None) {
        CliWriteOutcome::Wrote { rc, out, err } => (rc, out, err),
        CliWriteOutcome::Unchanged(line) => (0, vec![line], vec![]),
        CliWriteOutcome::AdmitDenied(why) => (1, vec![], vec![why]),
    }
}

pub type AdmitFn<'a> = &'a dyn Fn(&str) -> Result<(), String>;
pub type AdmitValueFn<'a> = &'a dyn Fn(&str, &Value, &Value) -> Result<(), String>;
/// [`RevertOpts::set_as`].
pub(crate) type SetAs<'a> = Option<Result<Option<&'a Scope>, &'a str>>;

/// Mutating CLI dispatch (`settings.cli_write`).
pub fn cli_write(
    product: &Product,
    argv: &[String],
    who: &str,
    admit: AdmitFn<'_>,
    scope: Option<&Scope>,
) -> CliWriteOutcome {
    run(product, argv, who, Some(admit), None, scope, None)
}

/// Mutating CLI dispatch (`settings.cli_write`) with value-level caller admission (e.g. `seats.guest_rights`).
pub(crate) fn cli_write_gated(
    product: &Product,
    argv: &[String],
    who: &str,
    admit: AdmitFn<'_>,
    admit_value: AdmitValueFn<'_>,
    scope: Option<&Scope>,
    set_as: SetAs<'_>,
) -> CliWriteOutcome {
    run(product, argv, who, Some(admit), Some(admit_value), scope, set_as)
}

/// Bare `settings [--json]`, the choices by group in the words of the console's page; None for every other line, and for a
/// product that offers no choice yet (its bare `settings` lists every key, as `settings get` does).
pub fn cli_choices(product: &Product, argv: &[String], may: choices::May<'_>) -> Option<(i64, Vec<String>, Vec<String>)> {
    if argv.first().is_some_and(|a| a != "--json" && !a.starts_with("--project")) || !choices::any(&product.cat) {
        return None;
    }
    let mut tail = argv.to_vec();
    let json = take_json(&mut tail);
    let (project, wrong) = extract_project(product, &mut tail);
    if let Some(why) = wrong.or_else(|| tail.first().map(|a| format!("unknown arg '{a}'"))) {
        return Some(tuple_err(2, format!("{} settings: {why}", product.name)));
    }
    Some(match choices::read(product, project.as_deref(), may) {
        Err(why) => tuple_err(1, format!("{} settings: the choices did not read: {why}", product.name)),
        Ok(doc) if json => (0, vec![doc.to_string()], vec![]),
        Ok(doc) => (0, choices::lines(product.name, &doc), vec![]),
    })
}

/// A word that is no subverb of this program, and the sentence that says so. `tail` is the words typed after it, so
/// a word of the other program's `settings` is answered with the verb here that does it, the words as typed and
/// this program's own name.
fn retired_subcommand(product: &Product, sub: &str, tail: &[String]) -> Option<String> {
    let name = product.name;
    let rest = |from: usize| {
        if tail.len() <= from {
            String::new()
        } else {
            format!(" {}", tail[from..].join(" "))
        }
    };
    let said = match sub {
        "add-key" => "a new key goes in this release's catalog (type, default, min and max or choices, doc) in the change that reads it; legacy settings.d files are no longer written".to_string(),
        "partition" => "nothing to partition: this release's catalogs give each key one owner, and `fleet settings diff` names a fab key in fleet's override as IGNORED".to_string(),
        "list" => format!("`{name} settings explain` names every key, `{name} settings search WORDS` finds one"),
        "log" => match tail.first() {
            Some(key) => format!("`{name} settings history {key}{}`", rest(1)),
            None => format!("`{name} settings history`"),
        },
        "show" => match tail.first() {
            Some(key) => format!("`{name} settings get {key}`"),
            None => format!("`{name} settings get`"),
        },
        _ => return None,
    };
    Some(said)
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

fn unknown_key_err(product: &Product, sub: &str, key: &str, project: Option<&str>) -> (i64, Vec<String>, Vec<String>) {
    tuple_err(1, format!("{} settings {sub}: {}", product.name, unknown_key_detail(product, sub, key, project)))
}

fn refused_out(product: &Product, sub: &str, why: &str) -> CliWriteOutcome {
    CliWriteOutcome::Wrote {
        rc: 1,
        out: vec![format!("{} settings {sub}: REFUSED; nothing written: {why}", product.name)],
        err: vec![],
    }
}

/// Why `key` is no key of this product, in the words of the verb asked (`sub`): a reader is told how to read it, a
/// writer how to change it.
fn unknown_key_detail(product: &Product, sub: &str, key: &str, project: Option<&str>) -> String {
    if let Some(place) = product.cat.read_elsewhere.get(key) {
        return format!(
            "{key} is still live, read elsewhere (not managed by `{} settings`): {place}",
            product.name
        );
    }
    let mut detail = format!("{key} is not a settings key ({})", product.not_a_key(key, sub));
    if let Some(note) = product.dead_key_note(key, project) {
        detail.push_str(&note);
    }
    if let Some(where_s) = not_here_word(product.name, key) {
        detail.push_str(&format!("; a {where_s}"));
    } else if product.known_elsewhere(key, sub).is_none() && product.cat.family_known(key) {
        detail.push_str("; if a message named it, it is a fixed value in the program now, and nothing can set it");
    }
    detail
}

/// Where a word of this shape lives when no catalog holds it. `node.pinned_drain_*` is fabd's own pin drain
/// (`fleetd-fab` engine.rs `pin_drain`, whose `node.pinned_drain_max_hold_s` reads 600 out of fabd.json's policy
/// today), so the word lives in fabd's policy file, written by `fab config set`, and in no settings catalog: saying
/// only "explain lists them" sent the reader to a list that names nothing.
fn not_here_word(product: &str, key: &str) -> Option<String> {
    if product != "fab" || !key.starts_with("node.pinned_drain_") {
        return None;
    }
    Some("word lives in fabd's own policy file (fabd.json, written by `fab config set`), which no settings catalog holds and no `fab settings` verb reads".to_owned())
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
    admit_value: Option<AdmitValueFn<'_>>,
    scope: Option<&Scope>,
    set_as: SetAs<'_>,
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

    if let Some(said) = retired_subcommand(product, sub, &tail) {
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
        "set" => run_set(product, &tail, project.as_deref(), who, writes.unwrap(), admit_value, scope),
        "revert" => run_revert(product, &tail, project.as_deref(), who, writes.unwrap(), admit_value, (scope, set_as)),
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

/// Take `--json` out of a `settings get` tail, wherever it stands: what is left is the key.
fn take_json(tail: &mut Vec<String>) -> bool {
    let mut asked = false;
    tail.retain(|a| {
        asked |= a == "--json";
        a != "--json"
    });
    asked
}

/// One key as a program reads it: what it reads now, the shipped default, the instant an override ends at (`null` when
/// none stands), and the engine's own sentence naming where the value came from.
fn json_entry(product: &Product, key: &str, value: &Value, source: &str) -> Value {
    val::map(vec![
        ("key", Value::Str(key.to_string())),
        ("value", value.clone()),
        ("default", product.cat.default_of(key).cloned().unwrap_or(Value::Null)),
        ("until", until_of(source).map_or(Value::Null, Value::Str)),
        ("source", Value::Str(source.to_string())),
    ])
}

fn run_get(product: &Product, tail: &[String], project: Option<&str>) -> (i64, Vec<String>, Vec<String>) {
    let mut tail = tail.to_vec();
    let json = take_json(&mut tail);
    if let Some(junk) = unknown_arg_in(&tail) {
        return unknown_arg_err(product, "get", junk);
    }
    let at_start = |k: &str| if product.cat.read_at_start(k) { ", read at start" } else { "" };
    let Some(key) = tail.first() else {
        if json {
            // One object for all: every key this door reads, each as `json_entry` shapes it. A key only fabd reads has
            // no value here to answer, so it says who holds it and how fabd reads it, and nothing more.
            let entries: Vec<Value> = product
                .entries(project)
                .into_iter()
                .map(|(k, v, src)| match product.cat.fabd_policy_reads(&k) {
                    Some(reads) => val::map(vec![("key", Value::Str(k)), ("fabd", Value::Str(reads.to_string()))]),
                    None => json_entry(product, &k, &v, &src),
                })
                .collect();
            let all = val::map(vec![
                ("product", Value::Str(product.name.to_string())),
                ("entries", Value::Array(entries)),
            ]);
            return (0, vec![val::dumps_compact(&all)], vec![]);
        }
        let lines = product
            .entries(project)
            .into_iter()
            .map(|(k, v, src)| match product.cat.fabd_reads(&k) {
                Some("start") => format!("{k}: read by fabd alone (read at start); `{} settings get {k}` asks it", product.name),
                Some(_) => format!("{k}: read by fabd alone; `{} settings get {k}` asks it", product.name),
                None => match product.cat.fabd_policy_reads(&k) {
                    Some("start") => format!("{k}: read by fabd (read at start); `{} settings get {k}` asks it", product.name),
                    Some(_) => format!("{k}: read by fabd; `{} settings get {k}` asks it", product.name),
                    None => format!("{k} = {} ({}{})", val::repr_py(&v), product.source_said(&k, project, &src), at_start(&k)),
                },
            })
            .collect();
        return (0, lines, vec![]);
    };
    let Some((v, src)) = product.lookup(key, project) else {
        return unknown_key_err(product, "get", key, project);
    };
    let canon = product.cat.resolve_key(key).unwrap_or(key);
    if json {
        // A key only fabd reads is not this host's to answer: a one-word tail rides to fabd (`fabd_ask`), and --json
        // is a second word, so this side says so rather than answering the catalog default as if it were fabd's.
        if let Some(reads) = product.cat.fabd_reads(canon) {
            return tuple_err(
                2,
                format!(
                    "{} settings get: --json cannot answer {canon}, which fabd reads {reads} on its own: {}",
                    product.name,
                    fabd_only(product.name, canon)
                ),
            );
        }
        let entry = json_entry(product, canon, &v, &src);
        return (0, vec![val::dumps_compact(&entry)], vec![]);
    }
    let mut lines = vec![format!("{canon} = {} ({}{})", val::repr_py(&v), product.source_said(canon, project, &src), at_start(canon))];
    lines.extend(product.row_lines(canon, &v));
    (0, lines, vec![])
}

/// The lines `settings get KEY` says for one key, as [`run_get`'s] single-key branch renders them: the canon key, the value's Python repr, where it reads from, and the shipped rows beneath.
pub fn get_lines(product: &Product, key: &str, project: Option<&str>) -> Vec<String> {
    let Some((v, src)) = product.lookup(key, project) else {
        return vec![];
    };
    let canon = product.cat.resolve_key(key).unwrap_or(key);
    let at_start = if product.cat.read_at_start(canon) { ", read at start" } else { "" };
    let mut lines = vec![format!("{canon} = {} ({}{at_start})", val::repr_py(&v), product.source_said(canon, project, &src))];
    lines.extend(product.row_lines(canon, &v));
    lines
}

/// Why a key only fabd reads is not written here, and the call that reaches its reader.
pub(super) fn fabd_only(product: &str, key: &str) -> String {
    format!(
        "{key} is read by fabd alone, from its own settings, never from this host's override: `{product} settings` of this \
         release takes it to fabd (config.set, with the caller's own right there)"
    )
}

/// The catalog name of a key only fabd reads (and writes via `config.set`).
fn fabds_own<'a>(product: &'a Product, key: &'a str) -> Option<&'a str> {
    product.cat.resolve_key(key).filter(|k| product.cat.fabd_reads(k).is_some())
}

/// The catalog name of any key whose value in force fabd resolves (`fabd.json` + `_global/settings.json` + live
/// `config.set`): both `fab settings get` and `fab config get` share fabd's single `config.get` resolver.
fn fabd_resolved<'a>(product: &'a Product, key: &'a str) -> Option<&'a str> {
    product.cat.resolve_key(key).filter(|k| product.cat.fabd_policy_reads(k).is_some())
}

/// A verb on one key that fabd resolves (`fabd_reads` for reads+writes; `fabd_policy` for reads): the lines this side
/// has to say and the one call the caller's client then makes to fabd with its own right; the front lends it none.
/// Err: why the write cannot go there. None: the verb is this side's own (another key, a list, or a line `run` refuses
/// by name).
pub fn fabd_ask(product: &Product, argv: &[String]) -> Option<Result<(Vec<String>, Value), String>> {
    if asks_help(argv) {
        return None;
    }
    let sub = argv.first()?.as_str();
    let mut tail = argv[1..].to_vec();
    let (project, wrong) = extract_project(product, &mut tail);
    if wrong.is_some() {
        return None;
    }
    let ask = |op: &str, key: &str, more: Vec<(&str, Value)>| {
        let mut call = vec![
            ("op".to_string(), Value::Str(op.to_string())),
            ("key".to_string(), Value::Str(key.to_string())),
            ("reads".to_string(), Value::Str(product.cat.fabd_policy_reads(key).unwrap_or_default().to_string())),
        ];
        call.extend(more.into_iter().map(|(k, v)| (k.to_string(), v)));
        Value::Object(call)
    };
    let default = |key: &str| product.cat.default_of(key).cloned().unwrap_or(Value::Null);
    if sub == "get" {
        let mut get_tail = tail.clone();
        let json = take_json(&mut get_tail);
        if let [key] = get_tail.as_slice() {
            if let Some(key) = fabd_resolved(product, key) {
                let mut more = vec![("default", default(key))];
                if json {
                    more.push(("json", Value::Bool(true)));
                }
                return Some(Ok((vec![], ask("config.get", key, more))));
            }
        }
    }
    if let ("explain", [key]) = (sub, tail.as_slice()) {
        let key = fabd_resolved(product, key)?;
        let said = product.explain_lines(key, &hostbinding::Host::live())?;
        return Some(Ok((said, ask("config.get", key, vec![("default", default(key))]))));
    }
    if !matches!(sub, "set" | "revert") {
        return None;
    }
    let parsed = parse_write_flags(product, sub, &tail, sub == "revert").ok()?;
    let key = parsed.operands.iter().take(if sub == "set" { 1 } else { usize::MAX }).find_map(|k| fabds_own(product, k))?;
    if parsed.because.trim().is_empty() {
        return Some(Err("settings writes need --because".to_string()));
    }
    let edits = !parsed.add.is_empty() || !parsed.drop.is_empty();
    if project.is_some() || parsed.until.is_some() || parsed.pin || edits {
        return Some(Err(format!("fabd holds one whole value of {key}, with no end time: --project, --until, --pin, --add and --drop do not reach it")));
    }
    let value = match (sub, parsed.operands.as_slice()) {
        ("revert", [_]) => default(key),
        ("revert", _) => return Some(Err(format!("{key} is read by fabd alone: revert it by itself"))),
        (_, [_, raw]) => {
            let entry = product.cat.entry(key)?;
            parse_cli_value_marked(
                entry.get("type").and_then(Value::as_str).unwrap_or("text"),
                raw,
                parsed.empty,
                matches!(entry.get("spaced"), Some(Value::Bool(true))),
            )
        }
        (_, [_]) if parsed.empty => parse_cli_value(product.cat.entry(key)?.get("type").and_then(Value::as_str).unwrap_or("text"), "", true),
        _ => return None,
    };
    if let Some(why) = super::catalog::write_error(key, &value, product.cat.entry(key)?) {
        return Some(Err(why));
    }
    Some(Ok((vec![], ask("config.set", key, vec![("value", value), ("because", Value::Str(parsed.because.clone()))]))))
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
        None => unknown_key_err(product, "explain", key, None),
    }
}

/// Description width a search hit line carries (chars) and cap on ranked partial hits.
const SEARCH_DOC_CHARS: usize = 100;
const SEARCH_PARTIAL_KEYS: usize = 8;

/// First sentence on one line. A dot inside a key such as `settings.temporary_hours` is not a stop.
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
    let (width, cap) = (SEARCH_DOC_CHARS, SEARCH_PARTIAL_KEYS);
    let mut ranked = Vec::new();
    let own = product.cat.keys.iter().map(|(key, entry)| {
        let default = format!("default {}", val::repr_py(entry.get("default").unwrap_or(&Value::Null)));
        (key, default, entry.get("doc").and_then(Value::as_str).unwrap_or(""))
    });
    let elsewhere = product.cat.read_elsewhere.iter().map(|(key, place)| (key, "not read here".to_string(), place.as_str()));
    for (key, default, doc) in own.chain(elsewhere) {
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
            ranked.push((held, by_name, key, default, doc));
        }
    }
    ranked.sort_unstable_by_key(|(held, named, key, _, _)| {
        (std::cmp::Reverse((held.len(), *named)), *key)
    });
    if ranked.first().is_some_and(|hit| hit.0.len() == needles.len()) {
        ranked.retain(|hit| hit.0.len() == needles.len());
    } else {
        ranked.truncate(cap);
    }
    let mut out = Vec::with_capacity(ranked.len());
    for (held, _, key, default, doc) in ranked {
        let mut line = format!("{key} ({default}) — {}", search_doc_line(doc, width));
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

/// A key or prefix this product's catalog holds no entry for. It does not ask whether the sibling knows it: a key
/// that lives there is answered with the reading call there.
fn no_such_key(product: &Product, key: &str) -> bool {
    let want = key.trim_end_matches(['.', '*']);
    let under = format!("{want}.");
    !want.is_empty() && !product.cat.keys.keys().any(|k| k == want || k.starts_with(&under))
}

fn run_history(product: &Product, tail: &[String]) -> (i64, Vec<String>, Vec<String>) {
    let bad_last = || tuple_err(2, format!("{} settings history: --last needs a positive integer", product.name));
    let mut key: Option<String> = None;
    let mut last: Option<usize> = None;
    let mut json = false;
    let mut i = 0;
    while i < tail.len() {
        match take_flag_if(tail, &mut i, "--last", true) {
            Err(_) => return bad_last(),
            Ok(Some(raw)) => match raw.parse::<usize>() {
                Ok(n) if n > 0 => last = Some(n),
                _ => return bad_last(),
            },
            Ok(None) if tail[i] == "--json" => {
                json = true;
                i += 1;
            }
            Ok(None) if tail[i].starts_with('-') || key.is_some() => {
                return unknown_arg_err(product, "history", &tail[i]);
            }
            Ok(None) => {
                key = Some(tail[i].clone());
                i += 1;
            }
        }
    }
    let lines = if json {
        product.history_lines_json(key.as_deref(), last)
    } else {
        product.history_lines(key.as_deref(), last)
    };
    // No write and no such key or prefix: a mistyped key, not a setting nobody changed. --json still answers [].
    if let Some(k) = key.as_deref().filter(|k| !json && lines.len() == 1 && no_such_key(product, k)) {
        return unknown_key_err(product, "history", k, None);
    }
    (0, lines, vec![])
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
    other_side: Option<String>,
    watches: Option<String>,
    empty: bool,
    replace: bool,
    pin: bool,
    all: bool,
    to_default: bool,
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
        } else if let Some(v) = take_flag_if(tail, &mut i, "--other-side", is_set)? {
            out.other_side = Some(v);
        } else if let Some(v) = take_flag_if(tail, &mut i, "--watches", is_set)? {
            out.watches = Some(v);
        } else if take_flag_if(tail, &mut i, "--owner-said", true)?.is_some() {
            // accepted and ignored
        } else if arg == "--empty" && is_set {
            out.empty = true;
            i += 1;
        } else if arg == "--replace" && is_set {
            out.replace = true;
            i += 1;
        } else if arg == "--pin" && is_set {
            out.pin = true;
            i += 1;
        } else if arg == "--default" && allow_all {
            out.to_default = true;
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
    admit_value: Option<AdmitValueFn<'_>>,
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
        other_side: parsed.other_side.as_deref(),
        watches: parsed.watches.as_deref(),
        scope,
        drop_name: None,
        word_edit: None,
        replace: parsed.replace,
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
            return refused_out(product, "set", &unknown_key_detail(product, "set", key, project));
        };
        // A bare NAME dropped from subagent_cap.by_family takes out NAME's word, whatever its count (scoped writers too).
        if let ([], [name]) = (parsed.add.as_slice(), parsed.drop.as_slice()) {
            if canon == BY_FAMILY && !name.contains('=') {
                if parsed.until.is_some() {
                    return wrote_err(2, format!("{} settings set: --drop NAME on {BY_FAMILY} takes no --until", product.name));
                }
                opts.drop_name = Some(name.as_str());
                opts.refuse_clear = false;
                let res = product.set_key(BY_FAMILY, Value::Array(vec![]), who, &opts, admit);
                let note = host_only_note(product, project, &res);
                return with_notes(product, canon, vec![], note, finish_write(product, "set", res, project));
            }
        }
        opts.word_edit = Some(WordEdit { add: &parsed.add, drop: &parsed.drop });
        opts.until = parsed.until.as_deref();
        opts.refuse_clear = false;
        let rows = super::swings::changes_of(&product.changes_path(), product.name, canon, project);
        let res = match admit_value {
            Some(check) => product.set_key_gated(canon, Value::Array(vec![]), who, &opts, admit, check),
            None => product.set_key(canon, Value::Array(vec![]), who, &opts, admit),
        };
        let stood = match &res {
            WriteResult::Wrote { old_value, new_value, .. } => words_back(product, canon, &rows, &parsed.add, old_value, new_value),
            _ => vec![],
        };
        let note = host_only_note(product, project, &res);
        return with_notes(product, canon, stood, note, finish_write(product, "set", res, project));
    }

    let (key, raw_val) = if parsed.empty && parsed.operands.len() == 1 {
        (parsed.operands[0].as_str(), "")
    } else if parsed.operands.len() == 2 {
        (parsed.operands[0].as_str(), parsed.operands[1].as_str())
    } else {
        return wrote_err(2, format!("{} settings set: name KEY and VALUE ({})", product.name, product.usage));
    };

    let Some(canon) = product.cat.resolve_key(key) else {
        return refused_out(product, "set", &unknown_key_detail(product, "set", key, project));
    };

    let entry = product.cat.entry(canon).unwrap();
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("text");
    let value = parse_cli_value_marked(kind, raw_val, parsed.empty, matches!(entry.get("spaced"), Some(Value::Bool(true))));
    opts.until = parsed.until.as_deref();
    // `set_key` takes the value by move; the tell reads the same value afterwards, so it keeps its own.
    let asked = value.clone();
    let rows = super::swings::changes_of(&product.changes_path(), product.name, canon, project);
    let res = match admit_value {
        Some(check) => product.set_key_gated(canon, value, who, &opts, admit, check),
        None => product.set_key(canon, value, who, &opts, admit),
    };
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
    // The value the key stands at now: the one the write moved to, or the asked one where it did not move.
    let stood = match &res {
        WriteResult::Unchanged(_) => stood_at(product, canon, &rows, &asked, false),
        WriteResult::Wrote { old_value, new_value, .. } if val::py_eq(old_value, new_value) => {
            stood_at(product, canon, &rows, &asked, false)
        }
        WriteResult::Wrote { new_value, .. } => stood_at(product, canon, &rows, new_value, true),
        _ => None,
    };
    let note = host_only_note(product, project, &res);
    with_notes(product, canon, stood.into_iter().collect(), note, finish_write(product, "set", res, project))
}

/// The shipped default of `key`, as a ledger row's side reads it.
fn default_of(product: &Product, key: &str) -> serde_json::Value {
    product.cat.entry(key).and_then(|e| e.get("default")).map_or(serde_json::Value::Null, val::to_serde)
}

fn stood_at(product: &Product, key: &str, rows: &[serde_json::Value], value: &Value, moved: bool) -> Option<String> {
    let (value, default) = (val::to_serde(value), default_of(product, key));
    // A number is itself however it is written: 1 and 1.0.
    let same = |held: &serde_json::Value| match (held.as_f64(), value.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => *held == value,
    };
    let line = super::swings::stood_before(rows, &default, key, same).or_else(|| {
        (!moved && same(&default) && rows.is_empty())
            .then(|| format!("  no write of this release ever put {key} here, so this is the shipped default"))
    })?;
    Some(format!("{line}. Next: {} settings history {key}", product.name))
}

/// The same for each word this `--add` put back into a list that did not hold it.
fn words_back(product: &Product, key: &str, rows: &[serde_json::Value], add: &[String], old: &Value, new: &Value) -> Vec<String> {
    let (default, old, new) = (default_of(product, key), val::to_serde(old), val::to_serde(new));
    add.iter()
        .filter_map(|word| {
            let has = |list: &serde_json::Value| list.as_array().is_some_and(|all| all.iter().any(|w| w.as_str() == Some(word)));
            if has(&old) || !has(&new) {
                return None;
            }
            let line = super::swings::stood_before(rows, &default, &format!("\"{word}\" in {key}"), has)?;
            Some(format!("{line}. Next: {} settings history {key}", product.name))
        })
        .collect()
}

/// Whether this machine has the product's shipped source catalog (`rust/crates/fleetd-store/src/settings/shipped_<product>.json`)
/// reachable from the active release or working tree. A public copy (`scripts/package-release`, no `home_repo` in
/// `artifact-manifest.json`, and no Fleet source checkout at `release_root`) has no such file, so `settings set`
/// keeps only the host-only reminder and never tells a newcomer to edit a file they do not have.
fn has_shipped_source_catalog(product: &Product) -> bool {
    let rel = format!("rust/crates/fleetd-store/src/settings/shipped_{}.json", product.name);
    if let Some(release_root) = product.release_root.clone().or_else(super::products::running_release_root) {
        return release_has_shipped_catalog(&release_root, &rel);
    }
    std::env::current_dir()
        .ok()
        .is_some_and(|cwd| path_has_shipped_catalog(&cwd, &rel))
}

fn path_has_shipped_catalog(dir: &std::path::Path, rel: &str) -> bool {
    dir.ancestors().any(|ancestor| ancestor.join(rel).is_file())
}

fn release_has_shipped_catalog(release_root: &std::path::Path, rel: &str) -> bool {
    if release_root.join(rel).is_file() {
        return true;
    }
    let manifest = release_root.join("artifact-manifest.json");
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&manifest, 1 << 20, false) else {
        return false;
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    doc.get("home_repo")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(std::path::Path::new)
        .filter(|p| p.is_absolute())
        .is_some_and(|repo| repo.join(rel).is_file())
}

fn host_only_note(product: &Product, project: Option<&str>, res: &WriteResult) -> Option<String> {
    if project.is_some() {
        return None;
    }
    let standing = matches!(
        res,
        WriteResult::Wrote { rc: 0, out, until: None, .. }
            if !out.first().is_some_and(|l| l.contains("the override that held it is dropped"))
    );
    standing.then(|| has_shipped_source_catalog(product).then(|| format!(
        "  note: only this machine; for everybody, put it in rust/crates/fleetd-store/src/settings/shipped_{}.json and revert this override",
        product.name
    ))).flatten()
}

fn with_notes(product: &Product, key: &str, stood: Vec<String>, host_note: Option<String>, outcome: CliWriteOutcome) -> CliWriteOutcome {
    match outcome {
        CliWriteOutcome::Unchanged(line) => {
            CliWriteOutcome::Unchanged(std::iter::once(line).chain(stood).collect::<Vec<_>>().join("\n"))
        }
        CliWriteOutcome::Wrote { rc: 0, mut out, err } => {
            out.extend(stood);
            out.extend(super::swings::note(product, key));
            out.extend(host_note);
            CliWriteOutcome::Wrote { rc: 0, out, err }
        }
        other => other,
    }
}

fn run_revert(
    product: &Product,
    tail: &[String],
    project: Option<&str>,
    who: &str,
    admit: &dyn Fn(&str) -> Result<(), String>,
    admit_value: Option<AdmitValueFn<'_>>,
    (scope, set_as): (Option<&Scope>, SetAs<'_>),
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
        scope,
        to_default: parsed.to_default,
        set_as,
        ..RevertOpts::default()
    };
    let keys = (!parsed.all).then_some(parsed.operands.as_slice());
    let single = (!parsed.all && parsed.operands.len() == 1).then(|| {
        let raw = parsed.operands[0].as_str();
        let canon = product.cat.resolve_key(raw).unwrap_or(raw).to_owned();
        let rows = super::swings::changes_of(&product.changes_path(), product.name, &canon, project);
        (canon, rows)
    });
    let res = match admit_value {
        Some(check) => product.revert_keys_gated(keys, parsed.all, who, &opts, admit, check),
        None => product.revert_keys(keys, parsed.all, who, &opts, admit),
    };
    let stood = match (&single, &res) {
        (Some((canon, rows)), WriteResult::Wrote { out, old_value, new_value, .. })
            if product.cat.has(canon) && !out.iter().any(|l| l.contains("the old name of")) =>
        {
            stood_at(product, canon, rows, new_value, !val::py_eq(old_value, new_value))
        }
        _ => None,
    };
    match (finish_write(product, "revert", res, project), stood) {
        (CliWriteOutcome::Wrote { rc: 0, mut out, err }, Some(line)) => {
            out.push(line);
            CliWriteOutcome::Wrote { rc: 0, out, err }
        }
        (other, _) => other,
    }
}

fn finish_write(product: &Product, sub: &str, res: WriteResult, project: Option<&str>) -> CliWriteOutcome {
    match res {
        WriteResult::Wrote { rc, out, err, .. } => CliWriteOutcome::Wrote { rc, out, err },
        WriteResult::Unchanged(line) => CliWriteOutcome::Unchanged(line),
        WriteResult::Refused(why) => refused_out(product, sub, &why),
        WriteResult::VersionConflict => refused_out(product, sub, "version conflict"),
        WriteResult::AdmitDenied(why) => CliWriteOutcome::AdmitDenied(why),
        WriteResult::UnknownKey(k) => refused_out(product, sub, &unknown_key_detail(product, sub, &k, project)),
    }
}

/// A value as the verb takes it (text), in its key's catalog type; text that does not read as that type stays text, for
/// the catalog to refuse by name. The owner door's form takes the same text.
pub fn parse_cli_value(kind: &str, raw: &str, empty: bool) -> Value {
    parse_cli_value_marked(kind, raw, empty, false)
}

pub fn parse_cli_value_marked(kind: &str, raw: &str, empty: bool, spaced: bool) -> Value {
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
            if spaced {
                // A marked key holds words with blanks. A comma ends a word, blank or not, when the next blank-free
                // token after it holds a "=" (a new word of the form NAME=…); a comma before a token with no "=" does
                // not split, so callers=A,B stays whole. No comma: one word whole. (fleet-demobd-claude's no on
                // f58a9c06685.)
                let mut parts = Vec::new();
                let mut start = 0;
                let bytes = t.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b',' {
                        let mut j = i + 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
                        let mut k = j;
                        while k < bytes.len() && bytes[k] != b',' && !bytes[k].is_ascii_whitespace() { k += 1; }
                        if t[j..k].contains('=') {
                            parts.push(Value::Str(t[start..i].trim().to_string()));
                            start = i + 1;
                        }
                    }
                    i += 1;
                }
                parts.push(Value::Str(t[start..].trim().to_string()));
                parts.retain(|s| !matches!(s, Value::Str(s) if s.is_empty()));
                return Value::Array(parts);
            }
            let parts: Vec<Value> = if t.contains(',') {
                t.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| Value::Str(s.to_string())).collect()
            } else {
                t.split_whitespace().map(|s| Value::Str(s.to_string())).collect()
            };
            Value::Array(parts)
        }
        "ranks" | "object" => {
            if let Ok(v @ Value::Object(_)) = val::loads_strict(t) {
                return v;
            }
            let pairs: Vec<(String, Value)> = t
                .split(',')
                .filter_map(|part| {
                    let (k, v) = part.trim().split_once('=')?;
                    let vs = v.trim();
                    let val_v = if vs.parse::<i64>().is_ok() {
                        Value::Int(vs.to_string())
                    } else {
                        Value::Str(vs.to_string())
                    };
                    Some((k.trim().to_string(), val_v))
                })
                .collect();
            if pairs.is_empty() { Value::Str(raw.to_string()) } else { Value::Object(pairs) }
        }
        _ => Value::Str(raw.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{path_has_shipped_catalog, release_has_shipped_catalog};

    #[test]
    fn a_marked_words_key_keeps_one_word_whole_where_an_unmarked_one_splits_at_blanks() {
        use crate::settings::catalog::Catalog;
        use crate::settings::products::Product;
        use crate::settings::val::Value;
        use super::{cli_write, parse_cli_value_marked, CliWriteOutcome};

        let line = "x=http://127.0.0.1:8955 agents=y-qwen notes=design";
        // The mark itself: one word whole for a marked key, three for an unmarked one; the comma form and JSON stay.
        assert_eq!(
            parse_cli_value_marked("words", line, false, true),
            Value::Array(vec![Value::Str(line.to_string())])
        );
        assert_eq!(
            parse_cli_value_marked("words", line, false, false),
            Value::Array(vec![
                Value::Str("x=http://127.0.0.1:8955".into()),
                Value::Str("agents=y-qwen".into()),
                Value::Str("notes=design".into()),
            ])
        );
        // A comma before a token with no "=" does not split (chat.join_rooms allows callers=ID[,ID]).
        assert_eq!(parse_cli_value_marked("words", "x=http://h callers=a,b,y=http://q", false, true),
            Value::Array(vec![Value::Str("x=http://h callers=a,b".into()), Value::Str("y=http://q".into())]));
        let one_caller = "x=http://h callers=a,b";
        assert_eq!(
            parse_cli_value_marked("words", one_caller, false, true),
            Value::Array(vec![Value::Str(one_caller.to_string())])
        );
        // A comma before a token that holds "=" starts a new word, blank or not (fleet-demobd-claude's no).
        for two in ["alpha=http://x, beta=http://y", "a=https://x,b=https://y", "lantern/F1=KEY1 Kim laptop,lantern/F2=KEY2 Tom"] {
            assert_eq!(
                parse_cli_value_marked("words", two, false, true),
                Value::Array(two.split(',').map(|s| Value::Str(s.trim().to_string())).collect()),
                "{two}"
            );
        }
        // The JSON form keeps several words for a marked key, as today.
        assert_eq!(
            parse_cli_value_marked("words", r#"["a b", "c d"]"#, false, true),
            Value::Array(vec![Value::Str("a b".into()), Value::Str("c d".into())])
        );

        // The case's own line through the verb: one word stored for the marked key, three for an unmarked one.
        let dir = std::env::temp_dir().join(format!("fleet-cli-spaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let product = Product::fleet(&global, None, Catalog::shipped_fleet());
        let set = |key: &str, val: &str| {
            let argv = vec!["set".to_string(), key.to_string(), val.to_string(), "--because".to_string(), "test".to_string()];
            match cli_write(&product, &argv, "test-op", &|_| Ok(()), None) {
                CliWriteOutcome::Wrote { rc, err, .. } => {
                    assert!(err.is_empty(), "{key}: {err:?}");
                    rc
                }
                CliWriteOutcome::Unchanged(line) => panic!("{key} unchanged: {line}"),
                CliWriteOutcome::AdmitDenied(why) => panic!("{key} denied: {why}"),
            }
        };
        assert_eq!(set("chat.join_rooms", line), 0);
        assert_eq!(set("stack.hold_seats", "a b c"), 0);
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(global.join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc["chat.join_rooms"], serde_json::json!([line]), "the marked key stores one word whole");
        assert_eq!(doc["stack.hold_seats"], serde_json::json!(["a", "b", "c"]), "an unmarked key splits as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shipped_catalog_detection_distinguishes_checkout_from_outside_dir() {
        let base = std::env::temp_dir().join(format!("fleet-cli-shipped-cat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("stranger/project");
        let checkout = base.join("repo");
        let nested = checkout.join("rust/crates/fleetd-store");
        let rel = "rust/crates/fleetd-store/src/settings/shipped_fleet.json";

        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(checkout.join("rust/crates/fleetd-store/src/settings")).unwrap();
        std::fs::write(checkout.join(rel), "{}\n").unwrap();

        assert!(!path_has_shipped_catalog(&outside, rel));
        assert!(path_has_shipped_catalog(&checkout, rel));
        assert!(path_has_shipped_catalog(&nested, rel));

        // Relative home_repo or unreadable/malformed manifest fails closed.
        let rel_bad = base.join("rel-bad");
        std::fs::create_dir_all(&rel_bad).unwrap();
        assert!(!release_has_shipped_catalog(&rel_bad, rel));
        std::fs::write(rel_bad.join("artifact-manifest.json"), "{not json").unwrap();
        assert!(!release_has_shipped_catalog(&rel_bad, rel));
        std::fs::write(rel_bad.join("artifact-manifest.json"), r#"{"home_repo":"."}"#).unwrap();
        assert!(!release_has_shipped_catalog(&rel_bad, rel));

        let _ = std::fs::remove_dir_all(&base);
    }
}
