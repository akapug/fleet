//! A seat home's subagent role recipes, rendered from the selected culture's role catalog (gen3 fleetd/seatconfig.py
//! `recipe`, `recipe_dir`, `plan_roles`, `apply_roles` 456-550; fleetd/culture.py `expand`, `render_roles`,
//! `snippet_faults`, `overlong` 147-400 and 797; fleetd/hooks/spawn_budget.py `role_settings`, `role_errors`,
//! `role_fence` 150-260; run by scripts/seat_config.py after every release selection).
//!
//! THE CATALOG is the culture's `agents.json` (its manifest's `carries.roles`, else `agents.json` in a culture with no
//! manifest): {role: {name, former_names, description, prompt, model, tools, delegates, disallowed_tools}} plus one
//! `snippets` object of shared text a role includes as `{{name}}`. A role's text has its snippets filled when the catalog is
//! read, then its settings slots ([`SLOT_KEYS`]) from this fleet's settings.
//! The per-role model, tools and delegation come from the overlay `<global>/seat-catalog.json` `subagent_roles` over the
//! catalog's own; an overlay that does not pass its law leaves the catalog's values standing, and the pass says why.
//!
//! THE GUARD refuses the whole render, naming the role, before any home is written: a role over
//! `culture.agent_description_chars` or `culture.agent_prompt_chars` (characters of the catalog's text with its snippets
//! filled, the measure those settings name and gen3's catalog test took), and the snippet law (gen3
//! `snippet_faults`): every role a snippet names includes its text, no role teaches the snippet's `teaches` pattern outside
//! it, no role holds one of its `forbid` patterns. Gen3 ran those checks in its tests only; the render is where a culture
//! change reaches a seat, so the render refuses what they refuse. NOT PORTED: gen3 `culture.ungranted_tools`
//! (bae1c46254, a prompt naming a tool its `tools:` line does not grant), which needs the harness tool table.
//!
//! THE FILES are fleet's only when marked: one `<role>.md` per role whose header carries [`MARKER`]. An existing file
//! fleet did not write (no marker, and not byte for byte what fleet would write) refuses the home, as does a link where a
//! recipe goes. `agents` may be a link only into the user's own `~/.claude/agents`. A role's former names are removed.
//! Writes go through the config writer (CAS on the read revision, a backup of what they replace).
//!
//! WHY (12-14, meta 167bfa23): gen5 rendered no role file. The installed ~/.claude/agents/*.md stood on gen3's 12-07
//! render, so no culture change since reached any seat's subagents.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite;
use fleetd_infra::regex::Regex;
use serde_json::{Map, Value};

/// The header line that marks a recipe as fleet's (gen3 seatconfig.py `MARKER`).
pub const MARKER: &str = "# fleet-managed native agent recipe";
/// The tools that reach another agent (gen3 spawn_budget.DELEGATION_TOOLS): a role that does not delegate is fenced off them.
pub const DELEGATION_TOOLS: [&str; 3] = ["Agent", "Task", "Workflow"];
/// The overlay file under the fleet global dir, and its role section (gen3 spawn_budget `OVERLAY_CONFIG`, `ROLE_SECTION`).
pub const OVERLAY_CONFIG: &str = "seat-catalog.json";
pub const ROLE_SECTION: &str = "subagent_roles";
/// The role budgets (gen3 culture.py `DESCRIPTION_CHARS`, `PROMPT_CHARS`).
pub const DESCRIPTION_CHARS_KEY: &str = "culture.agent_description_chars";
pub const PROMPT_CHARS_KEY: &str = "culture.agent_prompt_chars";
/// The catalog's shared text (gen3 culture.py `SNIPPETS`).
pub const SNIPPETS: &str = "snippets";
/// The settings slots: (slot, settings key) (gen3 culture.py `SLOTS`).
pub const SLOT_KEYS: [(&str, &str); 4] = [
    ("commit_author", "culture.commit_author"),
    ("tool_feedback", "culture.tool_feedback_seat"),
    ("lane_brief", "culture.lane_brief"),
    ("tool_guide", "culture.tool_guide"),
];
/// The part a culture with no manifest keeps its roles in (gen3 culturepaths `LAYOUT["roles"]`).
const ROLES_PART: &str = "agents.json";
const BACKGROUND_STARTERS: [&str; 1] = ["Bash"];
const BACKGROUND_DOORS: [&str; 2] = ["TaskStop", "TaskOutput"];

/// One catalog role.
#[derive(Debug, Clone, PartialEq)]
pub struct Role {
    pub name: String,
    pub former_names: Vec<String>,
    pub description: String,
    pub prompt: String,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    pub delegates: bool,
    pub disallowed_tools: Vec<String>,
}

/// A role's live settings row: which model reads it, what it may touch, whether it may reach another agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Values {
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    pub delegates: bool,
}

/// A culture's role catalog, its snippets filled (gen3 culture.py `_catalog`).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub roles: BTreeMap<String, Role>,
    pub snippets: Map<String, Value>,
}

/// What a pass renders: the roles with every slot filled, each role's values, and why the overlay did not apply ("" when it did).
#[derive(Debug, Clone)]
pub struct Render {
    pub roles: BTreeMap<String, Role>,
    pub values: BTreeMap<String, Values>,
    pub overlay_why: String,
}

/// One home's plan: the real recipe directory and each (file, Some(body) to write or None to remove).
pub type Plan = (PathBuf, Vec<(String, Option<String>)>);

fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    v?.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

/// `{{name}}` spans in `text` (gen3 culture.py `SLOT`, `\{\{([a-z_]+)\}\}`), each replaced by `fill(name)`, or kept when it
/// answers None; Err from `fill` stops the fill.
fn fill_slots(text: &str, mut fill: impl FnMut(&str) -> Result<Option<String>, String>) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let len = after.bytes().take_while(|b| b.is_ascii_lowercase() || *b == b'_').count();
        if len > 0 && after[len..].starts_with("}}") {
            let name = &after[..len];
            match fill(name)? {
                Some(v) => out.push_str(&v),
                None => out.push_str(&rest[at..at + 2 + len + 2]),
            }
            rest = &after[len + 2..];
        } else {
            out.push_str(&rest[at..=at]);
            rest = &rest[at + 1..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// The catalog file a culture carries (its manifest's `carries.roles`), None when it carries no roles.
pub fn catalog_path(culture: &Path) -> Result<Option<PathBuf>, String> {
    match fleetd_infra::fs::read_regular(&culture.join("culture.json")) {
        Ok(bytes) => {
            let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", culture.join("culture.json").display()))?;
            match doc.get("carries").and_then(|c| c.get("roles")) {
                Some(value @ Value::String(raw)) => {
                    let rel = raw.trim();
                    if rel.is_empty() || rel.contains("..") || Path::new(rel).is_absolute() {
                        return Err(format!("culture.json carries.roles is not a path: {value}"));
                    }
                    Ok(Some(culture.join(rel)))
                }
                Some(Value::Null) | None => Ok(None),
                Some(other) => Err(format!("culture.json carries.roles is not a path: {other}")),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(culture.join(ROLES_PART))),
        Err(e) => Err(format!("{}: {e}", culture.join("culture.json").display())),
    }
}

/// `text` with each snippet it names filled; a slot no snippet answers is kept for [`fill_values`].
fn fill_snippets(text: &str, snippets: &Map<String, Value>) -> Result<String, String> {
    fill_slots(text, |n| Ok(snippets.get(n).and_then(|row| row.get("text")).and_then(Value::as_str).map(str::to_owned)))
}

/// `text` with the culture's snippets, then this fleet's settings slots ([`slot_values`]), filled as a role's prompt is: what
/// a seat guide says (crate::guide). A slot neither answers refuses by name.
pub fn fill_text(culture: &Path, slots: &BTreeMap<String, String>, text: &str) -> Result<String, String> {
    if !text.contains("{{") { return Ok(text.to_owned()); }
    let snippets = load(culture)?.unwrap_or_default().snippets;
    fill_values(&fill_snippets(text, &snippets)?, slots)
}

/// A catalog document's roles with their snippets filled (gen3 culture.py `expand`); a missing name or a shape a role
/// cannot have refuses by name.
pub fn parse(doc: &Value) -> Result<Catalog, String> {
    let Some(obj) = doc.as_object() else { return Err("agents.json is not an object".into()) };
    let snippets = match obj.get(SNIPPETS) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(format!("agents.json {SNIPPETS} is not an object")),
    };
    let expand = |t: &str| fill_snippets(t, &snippets);
    let mut roles = BTreeMap::new();
    for (key, row) in obj.iter().filter(|(k, _)| k.as_str() != SNIPPETS) {
        let Some(row) = row.as_object() else { return Err(format!("role {key:?} is not an object")) };
        let name = row.get("name").and_then(Value::as_str).ok_or_else(|| format!("role {key:?} has no name"))?.to_owned();
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let tools = match row.get("tools") {
            None | Some(Value::Null) => None,
            Some(v) => Some(strings(Some(v)).ok_or_else(|| format!("role {key:?} tools is not a list"))?),
        };
        roles.insert(key.clone(), Role {
            name,
            former_names: strings(row.get("former_names")).unwrap_or_default(),
            description: expand(text("description"))?,
            prompt: expand(text("prompt"))?,
            model: row.get("model").and_then(Value::as_str).map(str::to_owned),
            tools,
            delegates: row.get("delegates").and_then(Value::as_bool).unwrap_or(false),
            disallowed_tools: strings(row.get("disallowed_tools")).unwrap_or_default(),
        });
    }
    Ok(Catalog { roles, snippets })
}

/// The selected culture's catalog: None when the culture carries no roles; an absent catalog file is an empty catalog
/// (gen3 `_catalog`: FileNotFoundError reads {}).
pub fn load(culture: &Path) -> Result<Option<Catalog>, String> {
    let Some(path) = catalog_path(culture)? else { return Ok(None) };
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => {
            let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            parse(&doc).map(Some).map_err(|e| format!("{}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(Catalog::default())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// {slot: text} under this fleet's settings (gen3 culture.py `slot_values`): an empty word, or one holding a newline or a
/// backtick, reads as the slot's neutral text. `tool_guide` is a fleet's own lines, taken whole and ended with a newline.
pub fn slot_values(settings: &Map<String, Value>) -> BTreeMap<String, String> {
    SLOT_KEYS.iter().map(|(slot, key)| {
        let v = settings.get(*key).and_then(Value::as_str).unwrap_or("").trim();
        let ok = !v.is_empty() && !v.contains(['\n', '\r', '\u{60}']);
        let text = match (*slot, ok) {
            ("tool_guide", _) if v.is_empty() => String::new(),
            ("tool_guide", _) => format!("{v}\n"),
            ("commit_author", true) => format!("author {v}"),
            ("commit_author", false) => "authored as the repo's own git config names".to_owned(),
            ("tool_feedback", true) => format!("the tool feedback contact: \u{60}fleet dm {v} -- <the call and its output>\u{60}"),
            ("tool_feedback", false) => "your parent, with the call and its output".to_owned(),
            (_, true) => {
                let (doc, section) = v.split_once('#').unwrap_or((v, ""));
                let section = if section.is_empty() { String::new() } else { format!(" \u{a7}{section}") };
                format!(" Test scope, clone and runner rules, and the measured numbers behind them: \u{60}{doc}\u{60}{section}.")
            }
            (_, false) => String::new(),
        };
        ((*slot).to_owned(), text)
    }).collect()
}

fn fill_values(text: &str, slots: &BTreeMap<String, String>) -> Result<String, String> {
    fill_slots(text, |n| slots.get(n).cloned().map(Some)
        .ok_or_else(|| format!("the culture names an unknown slot {{{{{n}}}}} (rust/crates/fleetd-seats/src/roles.rs SLOT_KEYS)")))
}

/// Every role with its slots filled (gen3 culture.py `render_roles`); an unknown slot refuses, naming the role.
pub fn render_roles(catalog: &Catalog, slots: &BTreeMap<String, String>) -> Result<BTreeMap<String, Role>, String> {
    catalog.roles.iter().map(|(key, role)| {
        let mut r = role.clone();
        r.description = fill_values(&role.description, slots).map_err(|e| format!("role {key:?}: {e}"))?;
        r.prompt = fill_values(&role.prompt, slots).map_err(|e| format!("role {key:?}: {e}"))?;
        Ok((key.clone(), r))
    }).collect()
}

/// A snippet pattern in Python's dialect. The one lookaround the catalogs hold, a LEADING negative lookbehind of a literal
/// (`(?i)(?<!don't )\brerun...`), is run exactly: a match whose start is preceded by that literal is skipped and the search
/// resumes one character on. Any other lookaround is refused by name (fleetd_infra::regex::python).
struct Pattern { rx: Regex, not_after: Option<(String, bool)> }

impl Pattern {
    fn new(pattern: &str) -> Result<Pattern, String> {
        let (flag, body) = pattern.strip_prefix("(?i)").map_or(("", pattern), |b| ("(?i)", b));
        let mut not_after = None;
        let mut rest = body;
        if let Some(after) = body.strip_prefix("(?<!") {
            if let Some(end) = after.find(')') {
                let lit = &after[..end];
                if !lit.is_empty() && !lit.contains(['\\', '.', '[', ']', '(', ')', '*', '+', '?', '{', '}', '|', '^', '$']) {
                    not_after = Some((lit.to_owned(), !flag.is_empty()));
                    rest = &after[end + 1..];
                }
            }
        }
        let rx = fleetd_infra::regex::python(&format!("{flag}{rest}"))?;
        Ok(Pattern { rx, not_after })
    }

    fn find<'h>(&self, hay: &'h str) -> Option<&'h str> {
        let mut at = 0;
        while at <= hay.len() {
            let m = self.rx.find_at(hay, at)?;
            let blocked = self.not_after.as_ref().is_some_and(|(lit, ci)| {
                let before = &hay[..m.start()];
                before.len() >= lit.len() && before.is_char_boundary(before.len() - lit.len()) && {
                    let tail = &before[before.len() - lit.len()..];
                    if *ci { tail.eq_ignore_ascii_case(lit) } else { tail == lit }
                }
            });
            if !blocked { return Some(m.as_str()); }
            at = m.start() + hay[m.start()..].chars().next().map_or(1, char::len_utf8);
        }
        None
    }
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [fault] for the rendered roles against the catalog's snippets (gen3 culture.py `snippet_faults`, with `fill` the slot
/// fill a rendered recipe took).
pub fn snippet_faults(prompts: &BTreeMap<String, String>, shared: &Map<String, Value>, slots: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for (name, row) in shared {
        let has = |k: &str, ok: fn(&Value) -> bool| row.get(k).is_some_and(ok);
        let bad: Vec<&str> = [("text", Value::is_string as fn(&Value) -> bool), ("roles", Value::is_array), ("teaches", Value::is_string), ("forbid", Value::is_array)]
            .into_iter().filter(|(k, ok)| !has(k, *ok)).map(|(k, _)| k).collect();
        if !bad.is_empty() {
            out.push(format!("snippet {name:?} has no {}", bad.join(" or ")));
            continue;
        }
        if SLOT_KEYS.iter().any(|(s, _)| s == name) {
            out.push(format!("snippet {name:?} shadows the settings slot of that name"));
        }
        let teaches = Pattern::new(row["teaches"].as_str().unwrap_or(""));
        let forbid: Result<Vec<(String, Pattern)>, String> = row["forbid"].as_array().into_iter().flatten()
            .map(|p| p.as_str().ok_or_else(|| "a forbid pattern is not text".to_owned()).and_then(|s| Pattern::new(s).map(|rx| (s.to_owned(), rx))))
            .collect();
        let (teaches, forbid) = match (teaches, forbid) {
            (Ok(t), Ok(f)) => (t, f),
            (Err(e), _) | (_, Err(e)) => {
                out.push(format!("snippet {name:?} holds a pattern that does not compile: {e}"));
                continue;
            }
        };
        let text = match fill_values(row["text"].as_str().unwrap_or(""), slots) {
            Ok(t) => t,
            Err(e) => {
                out.push(format!("snippet {name:?}: {e}"));
                continue;
            }
        };
        for (pattern, rx) in &forbid {
            if rx.find(&squash(&text)).is_some() {
                out.push(format!("snippet {name:?} teaches its own forbidden pattern {pattern:?}"));
            }
        }
        for role in row["roles"].as_array().into_iter().flatten() {
            let role = role.as_str().unwrap_or("");
            match prompts.get(role) {
                None => out.push(format!("snippet {name:?} names role {role:?}, which the catalog does not hold")),
                Some(p) if !p.contains(&text) => out.push(format!("role {role:?} does not include the {{{{{name}}}}} snippet")),
                Some(_) => {}
            }
        }
        for (role, prompt) in prompts {
            let rest = squash(&prompt.replace(&text, " "));
            if let Some(hit) = teaches.find(&rest) {
                out.push(format!("role {role:?} teaches {:?} outside the {{{{{name}}}}} snippet: {hit:?}", row["teaches"].as_str().unwrap_or("")));
            }
            for (pattern, rx) in &forbid {
                if rx.find(&squash(prompt)).is_some() {
                    out.push(format!("role {role:?} holds the pattern {pattern:?} the {{{{{name}}}}} snippet forbids"));
                }
            }
        }
    }
    out
}

/// [fault] for every role field over its budget, in characters of the catalog's text with its snippets filled (gen3
/// culture.py `overlong` over `roles()`).
pub fn overlong(roles: &BTreeMap<String, Role>, description_chars: u64, prompt_chars: u64) -> Vec<String> {
    let mut out = Vec::new();
    for (key, role) in roles {
        for (field, text, cap, setting) in [("description", &role.description, description_chars, DESCRIPTION_CHARS_KEY), ("prompt", &role.prompt, prompt_chars, PROMPT_CHARS_KEY)] {
            let size = text.chars().count() as u64;
            if size > cap {
                out.push(format!("role {key:?} {field} is {size} characters, over {setting} {cap}"));
            }
        }
    }
    out
}

fn model_ok(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphanumeric()) && s.chars().count() <= 64
        && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn tool_ok(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic()) && s.chars().count() <= 64
        && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '(' | ')' | '.' | '-'))
}

fn role_of<'r>(roles: &'r BTreeMap<String, Role>, name: &str) -> Option<(&'r String, &'r Role)> {
    roles.iter().find(|(_, r)| r.name == name || r.former_names.iter().any(|f| f == name))
}

/// [reason] an overlay `subagent_roles` section breaks (gen3 spawn_budget `role_errors`): one refuses the whole overlay.
pub fn role_errors(roles: &BTreeMap<String, Role>, fields: &Value) -> Vec<String> {
    let Some(fields) = fields.as_object() else { return vec![format!("{ROLE_SECTION} is not an object")] };
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (name, row) in fields {
        let Some((_, role)) = role_of(roles, name) else {
            let names: Vec<&str> = roles.values().map(|r| r.name.as_str()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            out.push(format!("{ROLE_SECTION}.{name} names no catalog role (accepted: {})", names.join(", ")));
            continue;
        };
        if !seen.insert(role.name.clone()) {
            out.push(format!("{ROLE_SECTION}.{name} duplicates role {}", role.name));
            continue;
        }
        let Some(row) = row.as_object() else {
            out.push(format!("{ROLE_SECTION}.{name} is not an object"));
            continue;
        };
        for (key, value) in row {
            match key.as_str() {
                "model" if !value.as_str().is_some_and(model_ok) => out.push(format!("{ROLE_SECTION}.{name}.model = {value} is not a model id or \"inherit\"")),
                "tools" => {
                    let Some(tools) = value.as_array().filter(|a| a.iter().all(|t| t.as_str().is_some_and(tool_ok))) else {
                        out.push(format!("{ROLE_SECTION}.{name}.tools is not a list of tool names"));
                        continue;
                    };
                    let has = |t: &str| tools.iter().any(|x| x.as_str() == Some(t));
                    if BACKGROUND_STARTERS.iter().any(|s| has(s)) {
                        for door in BACKGROUND_DOORS.iter().filter(|d| !has(d)) {
                            out.push(format!("{ROLE_SECTION}.{name}.tools allows Bash but is missing {door}"));
                        }
                    }
                }
                "delegates" if !value.is_boolean() => out.push(format!("{ROLE_SECTION}.{name}.delegates = {value} is not a flag")),
                "model" | "delegates" => {}
                _ => out.push(format!("{ROLE_SECTION}.{name}.{key} is not an overlay key (accepted: delegates, model, tools)")),
            }
        }
    }
    out
}

/// ({role: values}, why) from the overlay document over the catalog's own (gen3 spawn_budget `role_settings`): the catalog's
/// values stand whenever the overlay cannot answer, and `why` says which.
pub fn role_values(roles: &BTreeMap<String, Role>, overlay: Result<Option<Value>, String>) -> (BTreeMap<String, Values>, String) {
    let mut values: BTreeMap<String, Values> = roles.iter()
        .map(|(k, r)| (k.clone(), Values { model: r.model.clone(), tools: r.tools.clone(), delegates: r.delegates }))
        .collect();
    let doc = match overlay {
        Ok(Some(doc)) => doc,
        Ok(None) => return (values, String::new()),
        Err(why) => return (values, why),
    };
    let Some(fields) = doc.get(ROLE_SECTION) else { return (values, String::new()) };
    let errors = role_errors(roles, fields);
    if !errors.is_empty() {
        return (values, errors.join("; "));
    }
    for (name, row) in fields.as_object().into_iter().flatten() {
        let Some((key, _)) = role_of(roles, name) else { continue };
        let Some(v) = values.get_mut(key) else { continue };
        if let Some(m) = row.get("model").and_then(Value::as_str) { v.model = Some(m.to_owned()); }
        if let Some(d) = row.get("delegates").and_then(Value::as_bool) { v.delegates = d; }
        if let Some(t) = strings(row.get("tools")) { v.tools = Some(t); }
    }
    (values, String::new())
}

/// The overlay `<global>/seat-catalog.json`: Ok(None) when absent, Err(why) when it does not read.
pub fn read_overlay(global: &Path) -> Result<Option<Value>, String> {
    match fleetd_infra::fs::read_regular(&global.join(OVERLAY_CONFIG)) {
        Ok(bytes) => fleetd_infra::json::decode(&bytes).map(Some).map_err(|_| format!("{OVERLAY_CONFIG} unreadable: not json")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{OVERLAY_CONFIG} unreadable: {e}")),
    }
}

/// The tools the role is fenced off (gen3 spawn_budget `role_fence`): the delegation doors while it does not delegate, then
/// its own declared deny.
pub fn role_fence(role: &Role, values: &Values) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let doors = if values.delegates { &[][..] } else { &DELEGATION_TOOLS[..] };
    for t in doors.iter().map(|s| (*s).to_owned()).chain(role.disallowed_tools.iter().cloned()) {
        if !out.contains(&t) { out.push(t); }
    }
    out
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// One role's native agent definition (gen3 seatconfig.py `recipe`).
pub fn recipe(role: &Role, values: &Values) -> String {
    let mut lines = vec!["---".to_owned(), format!("name: {}", role.name), format!("description: {}", quote(&role.description))];
    if let Some(model) = values.model.as_deref().filter(|m| !m.is_empty()) {
        lines.push(format!("model: {model}"));
    }
    match &values.tools {
        None => {
            let fence = role_fence(role, values);
            if !fence.is_empty() {
                lines.push(format!("disallowedTools: [{}]", fence.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", ")));
            }
        }
        Some(tools) => {
            let mut allowed: Vec<&str> = Vec::new();
            let doors = if values.delegates { &DELEGATION_TOOLS[..] } else { &[][..] };
            for t in tools.iter().map(String::as_str).chain(doors.iter().copied()) {
                if !allowed.contains(&t) { allowed.push(t); }
            }
            lines.push(format!("tools: [{}]", allowed.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", ")));
        }
    }
    lines.push(MARKER.to_owned());
    format!("{}\n---\n{}\n", lines.join("\n"), role.prompt)
}

/// The real directory a home's recipes go into (gen3 seatconfig.py `recipe_dir`): `<cdir>/agents`, or, when that is a link,
/// only the user's own real `~/.claude/agents`.
pub fn recipe_dir(cdir: &Path, user_home: &Path) -> Result<PathBuf, String> {
    let agents = cdir.join("agents");
    let is_link = std::fs::symlink_metadata(&agents).is_ok_and(|m| m.file_type().is_symlink());
    if !is_link { return Ok(agents); }
    let real = std::fs::canonicalize(&agents).ok();
    let default = std::fs::canonicalize(user_home.join(".claude")).ok().map(|p| p.join("agents"));
    let owned = real.as_ref().and_then(|r| std::fs::metadata(r).ok())
        .is_some_and(|m| m.is_dir() && Some(std::os::unix::fs::MetadataExt::uid(&m)) == crate::home::effective_uid());
    match (real, default) {
        (Some(r), Some(d)) if r == d && owned => Ok(r),
        (_, d) => Err(format!("agent recipe directory is a symlink: {} (a link is followed only into {}, a real dir this user owns)",
            agents.display(), d.map_or_else(|| user_home.join(".claude/agents").display().to_string(), |d| d.display().to_string()))),
    }
}

fn read_text(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {}
    }
    let got = configwrite::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(got.exists.then_some(got.content))
}

fn marked(previous: &str) -> bool {
    let Some((header, _)) = previous.split_once("\n---\n") else { return false };
    let lines: Vec<&str> = header.lines().collect();
    lines.first() == Some(&"---") && lines.contains(&MARKER)
}

/// What the render would write into one home (gen3 seatconfig.py `plan_roles`), or why the home is refused: a link where a
/// recipe goes, or a recipe fleet did not write.
pub fn plan(cdir: &Path, roles: &BTreeMap<String, Role>, values: &BTreeMap<String, Values>, user_home: &Path) -> Result<Plan, String> {
    let dir = recipe_dir(cdir, user_home)?;
    let mut changes = Vec::new();
    for (key, role) in roles {
        let Some(v) = values.get(key) else { continue };
        for leaf in std::iter::once(&role.name).chain(role.former_names.iter()) {
            let path = dir.join(format!("{leaf}.md"));
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("custom agent recipe collision: {}", path.display()));
            }
            let Some(previous) = read_text(&path)? else { continue };
            let expected = recipe(&Role { name: leaf.clone(), ..role.clone() }, v);
            let unmarked = expected.replacen(&format!("{MARKER}\n"), "", 1);
            if !marked(&previous) && previous != expected && previous != unmarked {
                return Err(format!("custom agent recipe collision: {}", path.display()));
            }
        }
        for old in &role.former_names {
            if std::fs::symlink_metadata(dir.join(format!("{old}.md"))).is_ok() {
                changes.push((format!("{old}.md"), None));
            }
        }
        let body = recipe(role, v);
        if read_text(&dir.join(format!("{}.md", role.name)))?.as_deref() != Some(body.as_str()) {
            changes.push((format!("{}.md", role.name), Some(body)));
        }
    }
    Ok((dir, changes))
}

/// Write one home's plan (gen3 seatconfig.py `apply_roles`): each recipe through the config writer, a former name removed.
pub fn apply(dir: &Path, changes: &[(String, Option<String>)], backups: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (leaf, body) in changes {
        let path = dir.join(leaf);
        match body {
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", path.display())),
                _ => {}
            },
            Some(body) => {
                let got = configwrite::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                configwrite::write(&path, body, &got.revision, "markdown", backups).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// The render a pass writes into every home: the selected culture's catalog with its slots filled, each role's values over
/// the overlay, and the guard. Ok(None) when the culture carries no roles; Err names every fault, so nothing is written.
pub fn prepare(culture: &Path, global: &Path, settings: &Map<String, Value>) -> Result<Option<Render>, String> {
    let Some(catalog) = load(culture)? else { return Ok(None) };
    let slots = slot_values(settings);
    let roles = render_roles(&catalog, &slots)?;
    let num = |k: &str, d: u64| settings.get(k).and_then(Value::as_u64).unwrap_or(d);
    let mut faults = overlong(&catalog.roles, num(DESCRIPTION_CHARS_KEY, 180), num(PROMPT_CHARS_KEY, 7600));
    let prompts: BTreeMap<String, String> = roles.iter().map(|(k, r)| (k.clone(), r.prompt.clone())).collect();
    faults.extend(snippet_faults(&prompts, &catalog.snippets, &slots));
    if !faults.is_empty() {
        return Err(format!("role recipes not rendered: {}", faults.join("; ")));
    }
    let (values, overlay_why) = role_values(&roles, read_overlay(global));
    Ok(Some(Render { roles, values, overlay_why }))
}
