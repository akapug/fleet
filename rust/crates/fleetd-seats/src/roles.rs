//! THE CATALOG is the culture's `agents.json` (its manifest's `carries.roles`, else `agents.json` in a culture with no
//! manifest): {role: {name, former_names, description, prompt, model, tools, delegates, disallowed_tools, skills}} plus one
//! `snippets` object of shared text a role includes as `{{name}}`. A role's text has its snippets filled when the catalog is
//! read, then its settings slots ([`SLOT_KEYS`]) from this fleet's settings.
//! The per-role model, tools and delegation come from the overlay `<global>/seat-catalog.json` `subagent_roles` over the
//! catalog's own; an overlay that does not pass its law leaves the catalog's values standing, and the pass says why. A tool
//! the role itself denies (`disallowed_tools`) stays out of an overlay's list too. A role's `skills` are the ones Claude Code
//! puts whole into the helper's start; without the `Skill` tool it sends the helper no list of every skill.
//!
//! THE FILES are fleet's only when marked: one `<role>.md` per role whose header carries [`MARKER`]. An existing file
//! fleet did not write (no marker, and not byte for byte what fleet would write) refuses the home, as does a link where a
//! recipe goes. `agents` may be a link only into the user's own `~/.claude/agents`. A role's former names are removed.
//! Writes go through the config writer (CAS on the read revision, a backup of what they replace).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite::{self, Unsaved};
use fleetd_infra::regex::Regex;
use serde_json::{Map, Value};

pub const MARKER: &str = "# fleet-managed native agent recipe";
pub const DELEGATION_TOOLS: [&str; 3] = ["Agent", "Task", "Workflow"];
pub const OVERLAY_CONFIG: &str = "seat-catalog.json";
pub const ROLE_SECTION: &str = "subagent_roles";
pub const DESCRIPTION_CHARS_KEY: &str = "culture.agent_description_chars";
pub const PROMPT_CHARS_KEY: &str = "culture.agent_prompt_chars";
pub const SNIPPETS: &str = "snippets";
pub const SLOT_KEYS: [(&str, &str); 8] = [
    ("commit_author", "culture.commit_author"),
    ("tool_feedback", "culture.tool_feedback_seat"),
    ("lane_brief", "culture.lane_brief"),
    ("tool_guide", "culture.tool_guide"),
    ("land_by_lander", LAND_BY_LANDER_KEY),
    ("land_by_self", LAND_BY_SELF_KEY),
    // Seat-guide-only slots: crate::guide fills them, and any other text that names them gets nothing.
    (crate::guide::PAGE_ONE_SLOT, crate::guide::CONSTITUTION_PATH_KEY),
    (crate::guide::PINNED_RULES_SLOT, "inject.pinned_budget"),
];
/// How finished work reaches main, said once for a guide, a role and a started helper ([`land_words`]): in a project one
/// lander lands (`land.next.projects` holds it), `{room}` standing for its room, and in any other.
pub const LAND_BY_LANDER_KEY: &str = "land.words_by_lander";
pub const LAND_BY_SELF_KEY: &str = "land.words_by_self";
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
    pub skills: Vec<String>,
    pub omit_claude_md: bool,
}

/// A role's live settings row: which model reads it, what it may touch, whether it may reach another agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Values {
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    pub delegates: bool,
}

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

/// Maximum byte size of a culture manifest or roles catalog file read through `filecache`.
const ROLES_FILE_MAX_BYTES: u64 = 4 << 20;
/// Maximum cached parsed role catalogs held by `roles::load`.
const ROLES_CACHE_MAX: usize = 16;

type RolesCacheEntry = (PathBuf, std::sync::Arc<[u8]>, std::sync::Arc<Catalog>);
static ROLES_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<RolesCacheEntry>>> = std::sync::OnceLock::new();

fn roles_cache() -> &'static std::sync::Mutex<Vec<RolesCacheEntry>> {
    ROLES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new("seats.roles.catalog_cache", "roles.rs:ROLES_CACHE", "parsed roles catalog cache")
                .bound(ROLES_CACHE_MAX);
            let Some(held) = ROLES_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        std::sync::Mutex::new(Vec::new())
    })
}

/// The catalog file a culture carries (its manifest's `carries.roles`), None when it carries no roles.
pub fn catalog_path(culture: &Path) -> Result<Option<PathBuf>, String> {
    match fleetd_infra::filecache::read_bounded(&culture.join("culture.json"), ROLES_FILE_MAX_BYTES) {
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
            skills: strings(row.get("skills")).unwrap_or_default(),
            omit_claude_md: row
                .get("omit_claude_md")
                .or_else(|| row.get("omitClaudeMd"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Ok(Catalog { roles, snippets })
}

pub fn load(culture: &Path) -> Result<Option<Catalog>, String> {
    let Some(path) = catalog_path(culture)? else { return Ok(None) };
    match fleetd_infra::filecache::read_bounded(&path, ROLES_FILE_MAX_BYTES) {
        Ok(bytes) => {
            if let Ok(mut held) = roles_cache().lock() {
                if let Some(pos) = held.iter().position(|(p, b, _)| *p == path && std::sync::Arc::ptr_eq(b, &bytes)) {
                    let hit = std::sync::Arc::clone(&held[pos].2);
                    if pos + 1 < held.len() {
                        let entry = held.remove(pos);
                        held.push(entry);
                    }
                    return Ok(Some((*hit).clone()));
                }
            }
            let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            let parsed = parse(&doc).map_err(|e| format!("{}: {e}", path.display()))?;
            if let Ok(mut held) = roles_cache().lock() {
                let entry = (path, bytes, std::sync::Arc::new(parsed.clone()));
                fleetd_infra::filecache::hold_newest(&mut held, ROLES_CACHE_MAX, entry, |a, b| a.0 == b.0);
            }
            Ok(Some(parsed))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(Catalog::default())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Which file brings a helper the fleet's own tool guide ([`prepare`]): a rules file its home loads, or its recipe. The guide
/// files always hold it ([`crate::guide::Reads::slots`]); a recipe leaves the slot empty only for a home whose rules file is
/// seen to hold the words ([`crate::guide::home_says`]).
pub const GUIDE_ROUTE: &str = "guide";
pub const RECIPE_ROUTE: &str = "recipe";

pub fn slot_values(settings: &Map<String, Value>) -> BTreeMap<String, String> {
    SLOT_KEYS.iter().map(|(slot, key)| {
        let v = settings.get(*key).and_then(Value::as_str).unwrap_or("").trim();
        let ok = !v.is_empty() && !v.contains(['\n', '\r', '\u{60}']);
        let text = match (*slot, ok) {
            (crate::guide::PAGE_ONE_SLOT | crate::guide::PINNED_RULES_SLOT, _) => String::new(),
            ("tool_guide", _) if v.is_empty() => String::new(),
            ("tool_guide", _) => format!("{v}\n"),
            ("land_by_lander" | "land_by_self", _) => v.replace("{room}", "<the project's room>"),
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

/// How work reaches main in the project whose origin is `url` and whose room is `room`, in this fleet's words.
pub fn land_words(settings: &Map<String, Value>, url: Option<&str>, room: &str) -> String {
    let url = url.map(fleetd_infra::routeread::normalize_remote).filter(|u| !u.is_empty());
    let landed = settings.get("land.next.projects").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .filter_map(|row| serde_json::from_str::<Value>(row.split_once('=')?.1).ok()?.get("url")?.as_str().map(fleetd_infra::routeread::normalize_remote))
        .any(|of| Some(of) == url);
    let words = settings.get(if landed { LAND_BY_LANDER_KEY } else { LAND_BY_SELF_KEY }).and_then(Value::as_str).unwrap_or("");
    words.trim().replace("{room}", if room.is_empty() { "<the project's room>" } else { room })
}

fn fill_values(text: &str, slots: &BTreeMap<String, String>) -> Result<String, String> {
    fill_slots(text, |n| slots.get(n).cloned().map(Some)
        .ok_or_else(|| format!("the culture names an unknown slot {{{{{n}}}}} (rust/crates/fleetd-seats/src/roles.rs SLOT_KEYS)")))
}

pub fn render_roles(
    catalog: &Catalog,
    recipe_slots: &BTreeMap<String, String>,
    guide_slots: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, Role>, String> {
    catalog.roles.iter().map(|(key, role)| {
        let slots = match guide_slots {
            Some(g) if !role.omit_claude_md => g,
            _ => recipe_slots,
        };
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

pub fn snippet_faults(
    prompts: &BTreeMap<String, String>,
    shared: &Map<String, Value>,
    default_slots: &BTreeMap<String, String>,
    per_role_slots: &BTreeMap<String, &BTreeMap<String, String>>,
) -> Vec<String> {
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
        let raw_text = row["text"].as_str().unwrap_or("");
        let default_text = match fill_values(raw_text, default_slots) {
            Ok(t) => t,
            Err(e) => {
                out.push(format!("snippet {name:?}: {e}"));
                continue;
            }
        };
        for (pattern, rx) in &forbid {
            if rx.find(&squash(&default_text)).is_some() {
                out.push(format!("snippet {name:?} teaches its own forbidden pattern {pattern:?}"));
            }
        }
        let text_for = |role: &str| -> Result<String, String> {
            let slots = per_role_slots.get(role).copied().unwrap_or(default_slots);
            fill_values(raw_text, slots)
        };
        for role in row["roles"].as_array().into_iter().flatten() {
            let role = role.as_str().unwrap_or("");
            match (prompts.get(role), text_for(role)) {
                (None, _) => out.push(format!("snippet {name:?} names role {role:?}, which the catalog does not hold")),
                (Some(p), Ok(text)) if !p.contains(&text) => out.push(format!("role {role:?} does not include the {{{{{name}}}}} snippet")),
                (_, Err(e)) => out.push(format!("snippet {name:?}: {e}")),
                (Some(_), Ok(_)) => {}
            }
        }
        for (role, prompt) in prompts {
            let text = match text_for(role) {
                Ok(t) => t,
                Err(_) => continue,
            };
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
                if !allowed.contains(&t) && !role.disallowed_tools.iter().any(|d| d == t) { allowed.push(t); }
            }
            lines.push(format!("tools: [{}]", allowed.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", ")));
        }
    }
    if !role.skills.is_empty() {
        lines.push(format!("skills: [{}]", role.skills.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", ")));
    }
    if role.omit_claude_md {
        lines.push("omitClaudeMd: true".to_owned());
    }
    lines.push(MARKER.to_owned());
    format!("{}\n---\n{}\n", lines.join("\n"), role.prompt)
}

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

pub(crate) fn marked(previous: &str) -> bool {
    let Some((header, _)) = previous.split_once("\n---\n") else { return false };
    let lines: Vec<&str> = header.lines().collect();
    lines.first() == Some(&"---") && lines.contains(&MARKER)
}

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

// writes: <claude home>/agents; named seatconfig.claude_homes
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
                let change = |got: &configwrite::Read| Ok((got.content != *body).then(|| body.clone()));
                configwrite::update(&path, "markdown", backups, change).map_err(|e: Unsaved<String>| format!("{}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// The render a pass writes into every home: the selected culture's catalog with its slots filled, each role's values over
/// the overlay, and the guard. Ok(None) when the culture carries no roles; Err names every fault, so nothing is written.
/// [`GUIDE_ROUTE`] leaves [`tool_guide`]'s slot to the seat's rules file, the route a Claude program reads (its helpers read
/// it too); [`RECIPE_ROUTE`] carries the words here, for a program with no rules file of its own.
pub fn prepare(culture: &Path, global: &Path, settings: &Map<String, Value>, route: &'static str) -> Result<Option<Render>, String> {
    let Some(catalog) = load(culture)? else { return Ok(None) };
    let recipe_slots = slot_values(settings);
    let mut guide_slots = recipe_slots.clone();
    guide_slots.insert("tool_guide".to_owned(), String::new());
    let guide = (route == GUIDE_ROUTE).then_some(&guide_slots);
    let roles = render_roles(&catalog, &recipe_slots, guide)?;
    let per_role_slots: BTreeMap<String, &BTreeMap<String, String>> = catalog
        .roles
        .iter()
        .map(|(k, r)| (k.clone(), if route == GUIDE_ROUTE && !r.omit_claude_md { &guide_slots } else { &recipe_slots }))
        .collect();
    let num = |k: &str, d: u64| settings.get(k).and_then(Value::as_u64).unwrap_or(d);
    let mut faults = overlong(&catalog.roles, num(DESCRIPTION_CHARS_KEY, 180), num(PROMPT_CHARS_KEY, 7600));
    let prompts: BTreeMap<String, String> = roles.iter().map(|(k, r)| (k.clone(), r.prompt.clone())).collect();
    faults.extend(snippet_faults(&prompts, &catalog.snippets, &recipe_slots, &per_role_slots));
    if !faults.is_empty() {
        return Err(format!("role recipes not rendered: {}", faults.join("; ")));
    }
    let (values, overlay_why) = role_values(&roles, read_overlay(global));
    Ok(Some(Render { roles, values, overlay_why }))
}
