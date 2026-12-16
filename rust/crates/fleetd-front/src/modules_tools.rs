//! Duty 1's `fleet modules` and `fleet tools`: the last two pre-0.1 routed CLI verbs.
//!
//! - `fleet modules` (gen3 `fleetd/modulesfold.py`, `fleetd/seats/ops.py:944-954`, `cli_pieces.rs:43-114`):
//!   folded into `fleet pieces`. Help prints its usage (rc 0); read spellings (bare, `view`, `pieces`)
//!   delegate to duty 7's `fleet pieces list` with gen3's head note prepended to `notes`; every other
//!   gen 1 spelling refuses (rc 2) naming its replacement or proposed cut.
//! - `fleet tools [--json]` (gen3 `fleetd/toolkit.py`, `fleetd/seats/ops.py:674-679`, `cli_release.rs:470-750`):
//!   joins this release's `FEATURES.md` and `routes.json` at read time. Enforces `guard_tail` (`--json`
//!   switch and `-h`/`--help`), returns rc 3 (UNKNOWN, empty `lines`) whenever a release file is absent,
//!   unreadable, or malformed, and never falls back to an empty kit.
//!
//! Both verbs are strictly read-only (`never_writes`).

use fleetd_infra::argv::{asks_help, guard_tail};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The `cli.run` verbs this duty serves (ledger/duty1.jsonl `fleet modules` and `fleet tools`).
pub const VERBS: [&str; 2] = ["modules", "tools"];

// ------------------------------------------------------------------ fleet modules

const PIECES: &str = "fleet pieces";
const MODULES_USAGE: &str = "usage: fleet modules [args]\n\
fleet modules is folded into fleet pieces: `fleet pieces [list]`, `fleet pieces show PIECE`, \
`fleet pieces uninstall PIECE [--apply] [--because TEXT]`, `fleet pieces restore RUN [--apply]`";
const MODULES_SEAM_CUT: &str = "fleet modules seam: retired: package import censuses are retired; \
`fleet pieces list` lists the shipped pieces, so a lane adding a module needs no seam run.";
const MODULES_MR_WORDS: &[&str] = &["debt", "admit", "check", "apply"];
const MODULES_PIECES_NOTE: &str =
    "fleet modules pieces is `fleet pieces list` now (the release's own catalogue, fleetd/pieces.json)";
const MODULES_VIEW_NOTE: &str =
    "fleet modules is `fleet pieces list` now; per-project merge requests are handled by `fleet land`";

fn modules_mr_cut(what: &str) -> String {
    format!(
        "fleet modules {what}: retired: per-project merge requests are handled by `fleet land`; \
`fleet pieces list` is the catalogue of what can be switched now."
    )
}

/// gen3 `fleetd/modulesfold.py` `answer(args)`: `Ok(note)` answers as `fleet pieces list` under `note`;
/// `Err(text)` refuses with rc 2.
pub fn modules_answer(args: &[String]) -> Result<&'static str, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
    let sub = words.first().copied().unwrap_or("view");
    Err(match sub {
        "pieces" => return Ok(MODULES_PIECES_NOTE),
        "view" if words.len() > 1 => modules_mr_cut("view <project>"),
        "view" => return Ok(MODULES_VIEW_NOTE),
        "switch" => {
            let piece = words.get(1).copied().unwrap_or("PIECE");
            let state = words.get(2).copied().unwrap_or("");
            let how = match state {
                "off" => format!("`{PIECES} uninstall {piece} --apply --because TEXT` (a dry run without --apply)"),
                "on" | "default" => format!(
                    "`{PIECES} restore RUN --apply` with the run its uninstall printed (`{PIECES} show {piece}` names it)"
                ),
                _ => format!("`{PIECES} uninstall {piece}` or `{PIECES} restore RUN`"),
            };
            format!("fleet modules switch is folded into fleet pieces: {how}")
        }
        "preset" => format!(
            "fleet modules preset: retired: presets are retired; \
take each piece out with `{PIECES} uninstall PIECE --apply`"
        ),
        "loo" => format!(
            "fleet modules loo: retired: take a piece out and put it back with \
`{PIECES} uninstall PIECE --apply` then `{PIECES} restore RUN --apply`"
        ),
        "seam" => MODULES_SEAM_CUT.to_owned(),
        w if MODULES_MR_WORDS.contains(&w) => modules_mr_cut(w),
        _ if words.len() == 1 => modules_mr_cut("<project>"),
        _ => MODULES_USAGE.to_owned(),
    })
}

fn split_lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

fn refused_lines(text: &str, rc: i32) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: split_lines(text), rc }
}

// ------------------------------------------------------------------ fleet tools

pub const TOOLS_USAGE: &str = "usage: fleet tools [--json]\n\
Every shipped piece and its verbs, read from the shipped catalog (and routes.json when installed). Read-only.";
const SHIPPED_PIECES_JSON: &str = include_str!("../../fleetd-release/src/shipped_pieces.json");
#[cfg(test)]
const FEATURES_HEAD: &str = "Features";
#[cfg(test)]
const COMMANDS_HEAD: &str = "Where each old command went";
#[cfg(test)]
const TEAM_HEAD: &str = "Team tools";
#[cfg(test)]
const UNKNOWN: &str = "UNKNOWN";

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

/// Python `str.splitlines()` (covers `\r\n`, `\n`, `\r`, and Unicode line breaks).
#[cfg(test)]
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let brk = matches!(
            c,
            '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !brk {
            continue;
        }
        out.push(&text[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
            if let Some((j, _)) = chars.next() {
                end = j + 1;
            }
        }
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[cfg(test)]
fn cells(line: &str) -> Vec<String> {
    line.trim().trim_matches('|').split('|').map(|c| c.trim().to_owned()).collect()
}

#[cfg(test)]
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
            while j + 1 < b.len() && b[j] == b' ' && (b[j + 1].is_ascii_lowercase() || b[j + 1].is_ascii_digit()) {
                j += 2;
                while j < b.len() && (b[j].is_ascii_lowercase() || b[j].is_ascii_digit() || b[j] == b'-') {
                    j += 1;
                }
                groups += 1;
            }
            if groups > 0 {
                if let Some(close) = b[j..].iter().position(|c| *c == b'`') {
                    found.push(cell[start..j].to_owned());
                    i = j + close + 1;
                    continue 'scan;
                }
            }
        }
        i += 1;
    }
    found
}

#[cfg(test)]
fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
type FeatureRow = (String, String, Option<String>);
#[cfg(test)]
type CommandRow = (String, Vec<String>);

#[cfg(test)]
fn feature_rows(text: &str) -> (Vec<FeatureRow>, Vec<CommandRow>) {
    let mut features: Vec<FeatureRow> = Vec::new();
    let mut commands: Vec<CommandRow> = Vec::new();
    let (mut part, mut section): (Option<String>, Option<String>) = (None, None);
    for line in py_splitlines(text) {
        if let Some(head) = line.strip_prefix("## ") {
            part = Some(head.trim().to_owned());
            section = None;
        } else if line.starts_with("### ") && part.as_deref() == Some(FEATURES_HEAD) {
            section = Some(line[4..].trim().to_owned());
        } else if line.starts_with('|') && !line.starts_with("| Feature |") && !line.starts_with("|---") {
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

/// gen3 `toolkit.py` `route_of(verb, routes, aliases)`: summarizes a verb group's spellings after
/// each spelling's conditional one-hop alias.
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

#[cfg(test)]
fn kit(features_text: &str, routes_doc: &Value) -> Result<Vec<Tool>, String> {
    let (routes, aliases) = parse_routes_maps(routes_doc)?;
    let (features, commands) = feature_rows(features_text);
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
                    section.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| UNKNOWN.to_owned()),
                ),
                None => (UNKNOWN.to_owned(), UNKNOWN.to_owned()),
            };
            let verbs = verbs
                .into_iter()
                .map(|v| {
                    let route = route_of(&v, &routes, &aliases);
                    ToolVerb { verb: v, route }
                })
                .collect();
            Tool { name, section, status, verbs }
        })
        .collect();
    tools.sort_by_key(|t| order(&t.name));
    Ok(tools)
}

fn shipped_kit(routes_doc: Option<&Value>) -> Result<Vec<Tool>, String> {
    let tables = match routes_doc {
        Some(doc) => Some(parse_routes_maps(doc)?),
        None => None,
    };
    let catalog: Value = serde_json::from_str(SHIPPED_PIECES_JSON)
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

/// Duty 1's `fleet modules` and `fleet tools`.
pub struct ModulesToolsDuty {
    release: Arc<fleetd_release::ReleaseDuty>,
    release_root: Option<PathBuf>,
}

impl ModulesToolsDuty {
    pub fn new(release: Arc<fleetd_release::ReleaseDuty>, release_root: Option<PathBuf>) -> Self {
        Self { release, release_root }
    }

    fn serve_modules(&self, call: &Call<'_>, args: &[String]) -> Result<Value, Refusal> {
        if asks_help(args) {
            return Ok(CliAnswer::out(0, split_lines(MODULES_USAGE)).to_value());
        }
        let note = match modules_answer(args) {
            Ok(note) => note,
            Err(text) => return Ok(refused_lines(&text, 2).to_value()),
        };
        let mut req = Map::new();
        req.insert("words".into(), json!(["pieces", "list"]));
        let anon = json!({"name": "modules"});
        let listed = self.release.call(&Call {
            op: WORDS_OP,
            request: &req,
            caller: call.caller.or(Some(&anon)),
            roster: call.roster,
            deadline: call.deadline,
        })?;
        let lines = listed
            .get("lines")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let mut notes = vec![note.to_owned()];
        if let Some(extra) = listed.get("notes").and_then(Value::as_array) {
            notes.extend(extra.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        let rc = listed.get("rc").and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok()).unwrap_or(1);
        Ok(CliAnswer { lines, notes, rc }.to_value())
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
            Some("modules") => self.serve_modules(call, rest),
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
    fn modules_fold_matches_gen3_spellings() {
        for args in [&[][..], &["view"], &["pieces"], &["pieces", "--json"]] {
            assert!(modules_answer(&w(args)).is_ok(), "{args:?}");
        }
        let cases: &[(&[&str], &str)] = &[
            (&["switch", "ptyhold", "off", "--because", "x"], "fleet pieces uninstall ptyhold --apply"),
            (&["switch", "ptyhold", "on"], "fleet pieces restore RUN --apply"),
            (&["switch", "ptyhold", "default"], "fleet pieces restore RUN --apply"),
            (&["switch", "ptyhold"], "`fleet pieces uninstall ptyhold` or `fleet pieces restore RUN`"),
            (&["seam"], "retired"),
            (&["seam", "--tighten", "--apply"], "retired"),
            (&["debt", "fleet"], "per-project merge requests are handled by `fleet land`"),
            (&["admit", "fleet"], "per-project merge requests are handled by `fleet land`"),
            (&["check", "fleet"], "per-project merge requests are handled by `fleet land`"),
            (&["apply", "fleet"], "per-project merge requests are handled by `fleet land`"),
            (&["view", "fleet"], "retired"),
            (&["fleet"], "retired"),
            (&["preset", "all-off"], "retired"),
            (&["loo", "start"], "retired"),
            (&["a", "b"], "usage: fleet modules [args]"),
        ];
        for (args, expected) in cases {
            let err = modules_answer(&w(args)).unwrap_err();
            assert!(err.contains(expected), "{args:?}: got {err:?}, expected substring {expected:?}");
        }
    }

    #[test]
    fn toolkit_verbs_and_routes_match_gen3() {
        assert_eq!(
            verbs_in("`fleet chat meld` and `fab task show --json`, `fleetd x`, `lab`"),
            vec!["fleet chat meld", "fab task show"]
        );
        assert_eq!(verbs_in("`fleet -x` `fab y-z 9"), Vec::<String>::new());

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

    #[test]
    fn toolkit_preserves_team_rows_without_verbs_and_unknown_status() {
        let text = "## Features\n### Team tools\n| Secret access | not started | | | gap |\n\
                    ## Where each old command went\n| Uncatalogued | `fleet absent` |\n";
        let tools = kit(text, &json!({"routes": {}})).unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Secret access", "Uncatalogued"]);
        assert!(tools[0].verbs.is_empty());
        assert_eq!(tools[1].status, "UNKNOWN");
        assert_eq!(tools[1].section, "UNKNOWN");
        assert_eq!(tools[1].verbs[0].route, "unrouted");
        let rendered = render_tools(&tools);
        assert!(rendered[0].contains("not a runtime availability check"));
        assert!(rendered.iter().any(|l| l.contains("no verb yet")));
    }
}
