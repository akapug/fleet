//! `agentmap.verb_rows(root)`: every verb `<release>/routes.json` names, each with its
//! `FEATURES.md` tool gist or `"routed <route>"` — gen4 `cli_release.rs`'s `verb_rows`/`kit`/
//! `feature_rows`/`route_of`/`route_one`/`longest`/`dedupe`/`cells`/`verbs_in` vendored here for
//! the map index's `verbs` source (fleetd-store cannot depend on fleetd-bin). The parsing laws are
//! byte-for-byte the gen4 port of `fleetd/toolkit.py`; `JsonValue` is serde_json here.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

/// `<release>/routes.json`, parsed; `None` when it does not read or is not an object.
fn read_routes(release: &Path) -> Option<Value> {
    // fail-open-allow: a release tree with no readable routes.json gives no verb rows; the source reads UNKNOWN
    let raw = std::fs::read_to_string(release.join("routes.json")).ok()?;
    match serde_json::from_str(&raw).ok()? {
        doc @ Value::Object(_) => Some(doc),
        _ => None,
    }
}

/// `doc.get(key) or {}` as an object; `None` for a truthy value that is not one.
fn table<'a>(doc: &'a Value, key: &str) -> Option<Vec<(&'a String, &'a Value)>> {
    match doc.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(Vec::new()),
        Some(Value::Object(m)) => Some(m.iter().collect()),
        Some(Value::Array(a)) if a.is_empty() => Some(Vec::new()),
        Some(Value::String(s)) if s.is_empty() => Some(Vec::new()),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Some(Vec::new()),
        _ => None,
    }
}

/// `str.splitlines()`: `\n`, `\r\n` and `\r` all end a line; a trailing terminator adds no empty
/// final line, an interior one does.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let b = text.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\n' || b[i] == b'\r' {
            out.push(&text[start..i]);
            if b[i] == b'\r' && i + 1 < b.len() && b[i + 1] == b'\n' {
                i += 1;
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `str.strip()`: Unicode whitespace off both ends.
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `str.split()`: runs of whitespace, no empty fields.
fn py_split(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

/// toolkit.py `_cells(line)`.
fn cells(line: &str) -> Vec<String> {
    py_strip(line)
        .trim_matches('|')
        .split('|')
        .map(|c| py_strip(c).to_string())
        .collect()
}

/// `VERB.findall(cell)` for `r"`((?:fleet|fab|lab)(?: [a-z0-9][a-z0-9-]*)+)[^`]*`"`.
fn verbs_in(cell: &str) -> Vec<String> {
    let b = cell.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    'scan: while i < b.len() {
        if b[i] != b'`' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut j = start;
        let mut matched = false;
        for product in ["fleet", "fab", "lab"] {
            if b[start..].starts_with(product.as_bytes()) {
                j = start + product.len();
                matched = true;
                break;
            }
        }
        if matched {
            let mut groups = 0;
            while j + 1 < b.len()
                && b[j] == b' '
                && (b[j + 1].is_ascii_lowercase() || b[j + 1].is_ascii_digit())
            {
                j += 2;
                while j < b.len()
                    && (b[j].is_ascii_lowercase() || b[j].is_ascii_digit() || b[j] == b'-')
                {
                    j += 1;
                }
                groups += 1;
            }
            if groups > 0 {
                if let Some(close) = b[j..].iter().position(|c| *c == b'`') {
                    found.push(cell[start..j].to_string());
                    i = j + close + 1;
                    continue 'scan;
                }
            }
        }
        i += 1;
    }
    found
}

fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// fleetd/toolkit.py `_rows(text)`: the `## Features` rows (name -> status, section) in order and
/// the commands table.
/// The `## Features` rows: name, status, section (when the row names one).
type FeatureRows = Vec<(String, String, Option<String>)>;
/// The commands table: command, its verbs.
type CommandRows = Vec<(String, Vec<String>)>;

fn feature_rows(text: &str) -> (FeatureRows, CommandRows) {
    const FEATURES_HEAD: &str = "Features";
    const COMMANDS_HEAD: &str = "Where each old command went";
    let (mut features, mut commands): (FeatureRows, CommandRows) = (Vec::new(), Vec::new());
    let (mut part, mut section): (Option<String>, Option<String>) = (None, None);
    for line in py_splitlines(text) {
        if let Some(head) = line.strip_prefix("## ") {
            part = Some(py_strip(head).to_string());
            section = None;
        } else if line.starts_with("### ") && part.as_deref() == Some(FEATURES_HEAD) {
            section = Some(py_strip(&line[4..]).to_string());
        } else if line.starts_with('|')
            && !line.starts_with("| Feature |")
            && !line.starts_with("|---")
        {
            let c = cells(line);
            if part.as_deref() == Some(FEATURES_HEAD) && c.len() == 5 && !features.iter().any(|f| f.0 == c[0]) {
                features.push((c[0].clone(), c[1].clone(), section.clone()));
            } else if part.as_deref() == Some(COMMANDS_HEAD) && c.len() == 2 {
                commands.push((c[0].clone(), dedupe(verbs_in(&c[1]))));
            }
        }
    }
    (features, commands)
}

/// toolkit.py `_longest(words, entries)`.
fn longest<'a, T>(words: &[String], entries: &'a BTreeMap<String, T>) -> Option<(String, &'a T)> {
    (1..=words.len()).rev().find_map(|n| {
        let key = words[..n].join(" ");
        entries.get(&key).map(|v| (key, v))
    })
}

/// toolkit.py `_route_one`.
fn route_one(
    verb: &str,
    routes: &BTreeMap<String, String>,
    aliases: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut words: Vec<String> = verb.split(' ').map(String::from).collect();
    let alias = longest(&words, aliases);
    if let Some((key, target)) = &alias {
        if target.len() >= 2 {
            let mut rewritten = target.to_vec();
            rewritten.extend(words.iter().skip(py_split(key).len()).cloned());
            if let Some((_, route)) = longest(&rewritten, routes) {
                if route == "new" {
                    words = rewritten;
                }
            }
        }
    }
    match longest(&words, routes) {
        Some((_, route)) => route.clone(),
        None if alias.is_some() => "old".into(),
        None => "unrouted".into(),
    }
}

/// toolkit.py `route_of(verb, routes, aliases)`.
fn route_of(
    verb: &str,
    routes: &BTreeMap<String, String>,
    aliases: &BTreeMap<String, Vec<String>>,
) -> String {
    let child = format!("{verb} ");
    let mut spellings: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    spellings.insert(verb.to_string());
    for key in routes.keys().chain(aliases.keys()) {
        if key.starts_with(&child) {
            spellings.insert(key.clone());
        }
    }
    for (alias, target) in aliases {
        if target.len() < 2
            || !(alias == verb || alias.starts_with(&child) || verb.starts_with(&format!("{alias} ")))
        {
            continue;
        }
        let prefix = target.join(" ");
        for key in routes.keys() {
            if key.starts_with(&format!("{prefix} ")) {
                let spelling = format!("{alias}{}", &key[prefix.len()..]);
                if spelling.starts_with(&child) {
                    spellings.insert(spelling);
                }
            }
        }
    }
    let seen: std::collections::BTreeSet<String> = spellings
        .iter()
        .map(|sp| route_one(sp, routes, aliases))
        .filter(|r| r != "unrouted")
        .collect();
    if seen.is_empty() {
        "unrouted".into()
    } else {
        seen.into_iter().collect::<Vec<_>>().join("+")
    }
}

#[allow(dead_code)]
struct Tool {
    name: String,
    section: String,
    status: String,
    verbs: Vec<(String, String)>,
}

const TEAM_HEAD: &str = "Team tools";
const UNKNOWN: &str = "UNKNOWN";

/// toolkit.py `kit(features_text, routes_doc)`; `None` for a routes shape Python would raise on.
fn kit(text: &str, doc: &Value) -> Option<Vec<Tool>> {
    let (features, commands) = feature_rows(text);
    let mut routes = BTreeMap::new();
    for (k, v) in table(doc, "routes")? {
        routes.insert(k.clone(), v.as_str()?.to_string());
    }
    let mut aliases = BTreeMap::new();
    for (k, v) in table(doc, "aliases")? {
        if !k.contains(' ') {
            continue;
        }
        let Value::Array(items) = v else { return None };
        let target: Option<Vec<String>> =
            items.iter().map(|w| w.as_str().map(String::from)).collect();
        aliases.insert(k.clone(), target?);
    }
    let mut listed: Vec<(String, Vec<String>)> = Vec::new();
    for (name, verbs) in commands {
        match listed.iter_mut().find(|(n, _)| *n == name) {
            Some((_, have)) => *have = dedupe(have.iter().cloned().chain(verbs)),
            None => listed.push((name, verbs)),
        }
    }
    for (name, _status, section) in &features {
        if section.as_deref() == Some(TEAM_HEAD) && !listed.iter().any(|(n, _)| n == name) {
            listed.push((name.clone(), Vec::new()));
        }
    }
    let order = |name: &str| features.iter().position(|f| f.0 == name).unwrap_or(features.len());
    let mut tools: Vec<Tool> = listed
        .into_iter()
        .map(|(name, verbs)| {
            let (status, section) = match features.iter().find(|f| f.0 == name) {
                Some((_, status, section)) => (
                    status.clone(),
                    section
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| UNKNOWN.into()),
                ),
                None => (UNKNOWN.into(), UNKNOWN.into()),
            };
            let verbs = verbs
                .into_iter()
                .map(|v| {
                    let r = route_of(&v, &routes, &aliases);
                    (v, r)
                })
                .collect();
            Tool {
                name,
                section,
                status,
                verbs,
            }
        })
        .collect();
    tools.sort_by_key(|t| order(&t.name));
    Some(tools)
}

/// `agentmap.verb_rows(root)`: every verb `routes.json` names, each with its `FEATURES.md` tool
/// gist or `"routed <route>"`.
pub fn verb_rows(release: &Path) -> Result<Vec<(String, String)>, String> {
    let doc = read_routes(release)
        .ok_or_else(|| format!("unreadable routes.json under {}", release.display()))?;
    let mut gist: BTreeMap<String, String> = BTreeMap::new();
    let features_path = release.join("FEATURES.md");
    if features_path.exists() {
        // fail-open-allow: FEATURES.md that does not read leaves the verb gists empty, never an error
        if let Ok(text) = std::fs::read_to_string(&features_path) {
            if let Some(tools) = kit(&text, &doc) {
                for tool in tools {
                    for (verb, _) in tool.verbs {
                        gist.entry(verb)
                            .or_insert_with(|| format!("{} ({})", tool.name, tool.status));
                    }
                }
            }
        }
    }
    let routes = table(&doc, "routes")
        .ok_or_else(|| "routes.json has non-object routes".to_string())?;
    let mut out: Vec<(String, String)> = Vec::with_capacity(routes.len());
    for (v, route_val) in routes {
        let route_str = route_val.as_str().unwrap_or("");
        let doc_str = gist
            .get(v)
            .cloned()
            .unwrap_or_else(|| format!("routed {route_str}"));
        out.push((v.clone(), doc_str));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}
