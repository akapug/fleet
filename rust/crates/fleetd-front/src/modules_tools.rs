//! Duty 1's `fleet tools`, the pre-0.1 routed CLI verb this file still serves.
//!
//! The verb is strictly read-only (`never_writes`).
//!
//! `fleet modules` is not served here: routes.json retires it with its successor.
//! Both verbs are strictly read-only (`never_writes`).

use fleetd_infra::argv::guard_tail;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The `cli.run` verb this duty serves (ledger/duty1.jsonl `fleet tools`).
pub const VERBS: [&str; 1] = ["tools"];

fn split_lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

fn refused_lines(text: &str, rc: i32) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: split_lines(text), rc }
}

// ------------------------------------------------------------------ fleet tools

pub const TOOLS_USAGE: &str = "usage: fleet tools [--json]\n\
Every shipped piece and its verbs, read from the shipped catalog (and routes.json when installed). Read-only.";
fn shipped_pieces_json() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../fleetd-release/src/shipped_pieces.json"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolVerb {
    pub verb: String,
    pub route: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    pub section: String,
    pub status: String,
    pub verbs: Vec<ToolVerb>,
}

fn longest<'a, T>(words: &[String], entries: &'a BTreeMap<String, T>) -> Option<(String, &'a T)> {
    (1..=words.len()).rev().find_map(|n| {
        let key = words[..n].join(" ");
        entries.get(&key).map(|v| (key, v))
    })
}

fn route_one(verb: &str, routes: &BTreeMap<String, String>, aliases: &BTreeMap<String, Vec<String>>) -> String {
    let mut words: Vec<String> = verb.split_whitespace().map(str::to_owned).collect();
    let alias = longest(&words, aliases);
    if let Some((key, target)) = &alias {
        if target.len() >= 2 {
            let mut rewritten = (*target).clone();
            rewritten.extend(words.iter().skip(key.split_whitespace().count()).cloned());
            if let Some((_, route)) = longest(&rewritten, routes) {
                if route == "new" {
                    words = rewritten;
                }
            }
        }
    }
    match longest(&words, routes) {
        Some((_, route)) => route.clone(),
        None if alias.is_some() => "old".to_owned(),
        None => "unrouted".to_owned(),
    }
}

pub fn route_of(verb: &str, routes: &BTreeMap<String, String>, aliases: &BTreeMap<String, Vec<String>>) -> String {
    let aliases: BTreeMap<String, Vec<String>> =
        aliases.iter().filter(|(k, _)| k.contains(' ')).map(|(k, v)| (k.clone(), v.clone())).collect();
    let child = format!("{verb} ");
    let mut spellings = BTreeSet::new();
    spellings.insert(verb.to_owned());
    for key in routes.keys().chain(aliases.keys()) {
        if key.starts_with(&child) {
            spellings.insert(key.clone());
        }
    }
    for (alias, target) in &aliases {
        if target.len() < 2
            || !(alias == verb || alias.starts_with(&child) || verb.starts_with(&format!("{alias} ")))
        {
            continue;
        }
        let prefix = target.join(" ");
        let prefix_child = format!("{prefix} ");
        for key in routes.keys() {
            if key.starts_with(&prefix_child) {
                let spelling = format!("{alias}{}", &key[prefix.len()..]);
                if spelling.starts_with(&child) {
                    spellings.insert(spelling);
                }
            }
        }
    }
    let seen: BTreeSet<String> =
        spellings.iter().map(|sp| route_one(sp, routes, &aliases)).filter(|r| r != "unrouted").collect();
    if seen.is_empty() {
        "unrouted".to_owned()
    } else {
        seen.into_iter().collect::<Vec<_>>().join("+")
    }
}

fn json_table<'a>(doc: &'a Map<String, Value>, key: &str) -> Result<Vec<(&'a String, &'a Value)>, String> {
    match doc.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(Vec::new()),
        Some(Value::Object(m)) => Ok(m.iter().collect()),
        Some(Value::Array(a)) if a.is_empty() => Ok(Vec::new()),
        Some(Value::String(s)) if s.is_empty() => Ok(Vec::new()),
        Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) => Ok(Vec::new()),
        Some(_) => Err(format!("routes.json {key} is not an object")),
    }
}

/// The route of each command, and the words each two-word alias stands for.
type RouteMaps = (BTreeMap<String, String>, BTreeMap<String, Vec<String>>);

fn parse_routes_maps(routes_doc: &Value) -> Result<RouteMaps, String> {
    let doc = routes_doc.as_object().ok_or_else(|| "routes.json root is not an object".to_owned())?;
    let mut routes = BTreeMap::new();
    for (k, v) in json_table(doc, "routes")? {
        let route = v.as_str().ok_or_else(|| format!("routes.json routes[{k}] is not a string"))?;
        routes.insert(k.clone(), route.to_owned());
    }
    let mut aliases = BTreeMap::new();
    for (k, v) in json_table(doc, "aliases")? {
        if !k.contains(' ') {
            continue;
        }
        let items = v.as_array().ok_or_else(|| format!("routes.json aliases[{k}] is not a list"))?;
        let mut target = Vec::with_capacity(items.len());
        for w in items {
            let s = w.as_str().ok_or_else(|| format!("routes.json aliases[{k}] contains a non-string"))?;
            target.push(s.to_owned());
        }
        aliases.insert(k.clone(), target);
    }
    Ok((routes, aliases))
}

fn shipped_kit(routes_doc: Option<&Value>) -> Result<Vec<Tool>, String> {
    let tables = match routes_doc {
        Some(doc) => Some(parse_routes_maps(doc)?),
        None => None,
    };
    let catalog: Value = serde_json::from_str(shipped_pieces_json())
        .map_err(|e| format!("shipped_pieces.json did not parse: {e}"))?;
    let pieces = catalog
        .get("pieces")
        .and_then(Value::as_object)
        .ok_or_else(|| "shipped_pieces.json pieces is not an object".to_owned())?;
    let mut tools: Vec<Tool> = pieces
        .iter()
        .map(|(name, row)| {
            let section = match row.get("kind").and_then(Value::as_str).unwrap_or("other") {
                "foundation" => "Foundation".to_owned(),
                "plug-in" => "Plug-in".to_owned(),
                other => other.to_owned(),
            };
            let verbs: Vec<ToolVerb> = row
                .get("routes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|v| {
                            let route = match &tables {
                                Some((routes, aliases)) => route_of(v, routes, aliases),
                                None => "shipped".to_owned(),
                            };
                            ToolVerb { verb: v.to_owned(), route }
                        })
                        .collect()
                })
                .unwrap_or_default();
            Tool { name: name.clone(), section, status: "shipped".to_owned(), verbs }
        })
        .collect();
    tools.sort_by(|a, b| a.section.cmp(&b.section).then_with(|| a.name.cmp(&b.name)));
    Ok(tools)
}

fn read_text(path: &Path) -> Result<String, (String, String)> {
    let bytes = read_regular(path).map_err(|e| (path.display().to_string(), e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| (path.display().to_string(), e.to_string()))
}

/// The tools, and the files they were read from.
type Kit = (Vec<Tool>, Vec<&'static str>);

fn read_kit(release_root: Option<&Path>) -> Result<Kit, (String, String)> {
    if let Some(root) = release_root {
        let routes_path = root.join("routes.json");
        if routes_path.exists() {
            let routes_text = read_text(&routes_path)?;
            let routes_doc: Value = serde_json::from_str(&routes_text)
                .map_err(|e| (routes_path.display().to_string(), e.to_string()))?;
            let tools = shipped_kit(Some(&routes_doc)).map_err(|e| (routes_path.display().to_string(), e))?;
            return Ok((tools, vec!["shipped_pieces.json", "routes.json"]));
        }
    }
    let tools = shipped_kit(None).map_err(|e| ("shipped_pieces.json".to_owned(), e))?;
    Ok((tools, vec!["shipped_pieces.json"]))
}

pub fn render_tools(tools: &[Tool]) -> Vec<String> {
    let mut out = vec![format!(
        "fleet tools: {} shipped pieces; read from the shipped catalog and routes.json when installed \
(new/old/shipped = declared routes, unrouted = no entry; not a runtime availability check)",
        tools.len()
    )];
    let mut section: Option<&str> = None;
    for tool in tools {
        if section != Some(tool.section.as_str()) {
            section = Some(&tool.section);
            out.push(tool.section.clone());
        }
        let verbs = if tool.verbs.is_empty() {
            "no verb yet".to_owned()
        } else {
            tool.verbs.iter().map(|v| format!("{} ({})", v.verb, v.route)).collect::<Vec<_>>().join(", ")
        };
        out.push(format!("  {:<12} {}: {verbs}", tool.status, tool.name));
    }
    out
}

fn tools_json(tools: &[Tool], sources: &[&str]) -> String {
    let rows: Vec<PyJson> = tools
        .iter()
        .map(|t| {
            let verbs = t
                .verbs
                .iter()
                .map(|v| PyJson::obj([("verb", PyJson::str(&v.verb)), ("route", PyJson::str(&v.route))]))
                .collect();
            PyJson::obj([
                ("name", PyJson::str(&t.name)),
                ("section", PyJson::str(&t.section)),
                ("status", PyJson::str(&t.status)),
                ("verbs", PyJson::Array(verbs)),
            ])
        })
        .collect();
    let doc = PyJson::obj([
        ("schema", PyJson::int(1)),
        ("sources", PyJson::Array(sources.iter().map(|s| PyJson::str(s)).collect())),
        ("tools", PyJson::Array(rows)),
    ]);
    pyjson::dumps_indented(&doc, 2)
}

/// `fleet tools [--json]`.
pub fn serve_tools(args: &[String], release_root: Option<&Path>) -> CliAnswer {
    if let Some((rc, text)) = guard_tail("fleet tools", args, &["--json"], &[], TOOLS_USAGE) {
        return if rc == 0 { CliAnswer::out(0, split_lines(&text)) } else { refused_lines(&text, rc) };
    }
    let (tools, sources) = match read_kit(release_root) {
        Ok(res) => res,
        Err((file, why)) => {
            return refused_lines(&format!("fleet tools: UNKNOWN - {file} did not read ({why}); no kit is listed"), 3);
        }
    };
    if args.iter().any(|a| a == "--json") {
        CliAnswer::out(0, split_lines(&tools_json(&tools, &sources)))
    } else {
        CliAnswer::out(0, render_tools(&tools))
    }
}

// ------------------------------------------------------------------ Duty 1 seam

fn never_writes(_request: &Map<String, Value>) -> bool {
    false
}

/// Duty 1's `fleet tools`.
pub struct ModulesToolsDuty {
    release_root: Option<PathBuf>,
}

impl ModulesToolsDuty {
    pub fn new(release_root: Option<PathBuf>) -> Self {
        Self { release_root }
    }
}

impl Duty for ModulesToolsDuty {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let words = call.words();
        let rest = words.get(1..).unwrap_or_default();
        match words.first().map(String::as_str) {
            Some("tools") => Ok(serve_tools(rest, self.release_root.as_deref()).to_value()),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(never_writes as Writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_verbs_route_folds_its_aliases_and_children() {
        // Old alias target keeps the original route; bare old + new child is new+old.
        let routes: BTreeMap<String, String> = [
            ("fleet example", "new"),
            ("fab example", "old"),
            ("fab example list", "new"),
            ("lab eval", "new"),
            ("fab special", "new"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let aliases: BTreeMap<String, Vec<String>> = [
            ("fleet example", w(&["fab", "example"])),
            ("fleet eval", w(&["lab", "eval"])),
            ("fleet example list", w(&["fab", "special"])),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        assert_eq!(route_of("fleet example", &routes, &aliases), "new");
        assert_eq!(route_of("fleet eval", &routes, &aliases), "new");
        assert_eq!(route_of("fleet example list", &routes, &aliases), "new");

        let split_routes: BTreeMap<String, String> =
            [("fab example", "old"), ("fab example list", "new")].into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        let split_aliases: BTreeMap<String, Vec<String>> =
            [("fleet example", w(&["fab", "example"]))].into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        assert_eq!(route_of("fleet example", &split_routes, &split_aliases), "new+old");

        // Word fragments never match.
        let frag_routes: BTreeMap<String, String> =
            [("fleet example", "old"), ("fleet example list", "new"), ("fleet examples", "new")]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
        let empty_aliases = BTreeMap::new();
        assert_eq!(route_of("fleet example list", &frag_routes, &empty_aliases), "new");
        assert_eq!(route_of("fleet example", &frag_routes, &empty_aliases), "new+old");
        assert_eq!(route_of("fleet absent", &frag_routes, &empty_aliases), "unrouted");
    }
}
