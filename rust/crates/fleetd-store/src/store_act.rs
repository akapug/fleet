//! The read-only projection of Gen3's store/acts.py and rungs/door_notes.py
//! (d19e14457094a). Route detection takes data only; it has no tool dispatcher.

use crate::settings_catalog::SettingsCatalog;
use crate::settings_ops::{SettingsEngine, SettingsError};
use crate::store_model::{act_route, recency, routes, StoreEntry, STATUS_PROVISIONAL};
use crate::store_resolve::Lane;
use fleetd_infra::shell;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

pub(crate) const DEFAULTS: &str = include_str!("store_act/settings.json");
const LINE_CAP: &str = "door.line_bytes";
const READ_ONLY: &str = "door.read_only_flags";
const BRIEF_HEAD: &str = "doors.brief_head_words";
const BRIEF_KINDS: &str = "doors.brief_kinds";
const CHANGE_CONES: &str = "doors.change_cones";
const CMD_DEPTH: &str = "doors.cmd_prefix_words";
const CMD_RUNNERS: &str = "doors.cmd_runners";
const OPTION_VALUES: &str = "doors.cmd_option_values";
const SHELL_DEPTH: &str = "judge.max_depth";

type Route = (String, String);
type Cells<'a> = BTreeMap<String, Vec<&'a StoreEntry>>;

pub(crate) fn settings_for(state_root: &Path) -> SettingsEngine {
    let mut catalog = SettingsCatalog::new();
    catalog
        .load_json_str("door-notes.json", DEFAULTS)
        .expect("shipped act route settings");
    SettingsEngine::new(state_root, catalog)
}

/// Detect the `(route, label)` pairs a tool act (or raw shell command when `tool` is `None`)
/// stands in against `cells`. Returns `Ok(None)` when shell syntax is unresolved.
pub(crate) fn stands(
    tool: Option<&str>,
    input: &Value,
    raw_command: &str,
    cells: &BTreeSet<String>,
    settings: &SettingsEngine,
    now: f64,
) -> Result<Option<Vec<Route>>, SettingsError> {
    let field = |name| input[name].as_str().unwrap_or("");
    let detected = match tool {
        Some("Write" | "Edit" | "MultiEdit" | "NotebookEdit") => {
            let tool = tool.unwrap();
            let path = field(if tool == "NotebookEdit" {
                "notebook_path"
            } else {
                "file_path"
            });
            edit_routes(tool, path, cells)
        }
        None | Some("Bash" | "Monitor") => {
            let command = if tool.is_some() {
                field("command")
            } else {
                raw_command
            };
            let found = settings.get_many(
                &[
                    READ_ONLY,
                    CMD_DEPTH,
                    CMD_RUNNERS,
                    OPTION_VALUES,
                    SHELL_DEPTH,
                ],
                None,
                now,
            )?;
            let Some(detected) = shell_routes(
                command,
                cells,
                &found[READ_ONLY].value,
                size(&found[CMD_DEPTH].value),
                &found[CMD_RUNNERS].value,
                &found[OPTION_VALUES].value,
                size(&found[SHELL_DEPTH].value),
            ) else {
                return Ok(None);
            };
            detected
        }
        Some(tool) => {
            let found = settings.get_many(&[BRIEF_HEAD, BRIEF_KINDS, CHANGE_CONES], None, now)?;
            brief_routes(
                tool,
                field("description"),
                field("prompt"),
                field("message"),
                size(&found[BRIEF_HEAD].value),
                &found[BRIEF_KINDS].value,
                &found[CHANGE_CONES].value,
            )
        }
    };
    Ok(Some(detected))
}

/// gen3 `miss.py:290 act_cell(tool)`: the route cell a transcript reader stands in, proven by the
/// door's own detection, else the act.cmd grammar's first two words. Only a Bash call with a
/// non-empty command names a cell; anything else is None (never a guessed cell).
pub(crate) fn act_cell(
    tool: &str,
    input: &Value,
    settings: &SettingsEngine,
    now: f64,
) -> Option<String> {
    if tool != "Bash" {
        return None;
    }
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    if command.trim().is_empty() {
        return None;
    }
    // gen3 reads `_shell_routes(call, frozenset())`: fleet cells come back unfiltered (act.cmd.* is
    // the one family a declared set gates), so an empty cell set yields every act.fleet route.
    if let Ok(Some(detected)) = stands(Some("Bash"), input, "", &BTreeSet::new(), settings, now) {
        if let Some((route, _)) = detected.iter().find(|(r, _)| r.starts_with("act.fleet.")) {
            return Some(route.clone());
        }
    }
    let runners: BTreeSet<String> = settings
        .get(CMD_RUNNERS, None, now)
        .ok()
        .map(|r| words(&r.value).map(str::to_lowercase).collect())
        .unwrap_or_default();
    let options = settings.get(OPTION_VALUES, None, now).map_or(Value::Null, |r| r.value);
    let depth = settings.get(SHELL_DEPTH, None, now).ok().and_then(|r| r.value.as_u64()).unwrap_or(4) as usize;
    let values = parse_option_values(&options);
    let read = read_local_shell(command, depth)?;
    // gen3 `call.local()` keeps the commands that run here, at the top level or in a `sh -c`
    // (a remote shell's text is never a reader's own act).
    for c in read.commands.iter().filter(|c| c.host.is_none() && matches!(c.origin, "top" | "shell-c")) {
        let argv: Vec<&str> = c.words.iter().filter(|w| !w.dynamic).map(|w| w.text.as_str()).collect();
        let i = skip_runners(&argv, &runners, &values);
        if i >= argv.len() {
            continue;
        }
        let program = shell::basename(argv[i]).to_lowercase();
        // A fleet product word stays on the act.fleet path, never act.cmd.
        if matches!(program.as_str(), "fleet" | "fab") {
            continue;
        }
        let mut head = vec![program];
        if let Some(next) = argv.get(i + 1) {
            let low = next.to_lowercase();
            if cmd_word(&low) {
                head.push(low);
            }
        }
        return Some(format!("act.cmd.{}", head.join(".")));
    }
    None
}

fn parse_option_values(options: &Value) -> BTreeMap<String, BTreeSet<&str>> {
    let mut values: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (program, opts) in words(options).filter_map(|row| row.split_once(':')) {
        values.entry(program.trim().to_lowercase()).or_default().extend(opts.split('|').map(str::trim));
    }
    values
}

fn read_local_shell(command: &str, max_depth: usize) -> Option<shell::Read> {
    shell::read_local_routes(command, shell::ShellReadConfig { max_depth, ..shell::ShellReadConfig::default() }).ok()
}

fn skip_runners(argv: &[&str], runners: &BTreeSet<String>, values: &BTreeMap<String, BTreeSet<&str>>) -> usize {
    let mut i = 0;
    while i < argv.len() && runners.contains(&shell::basename(argv[i]).to_lowercase()) {
        i = past_options(argv, i, values);
    }
    i
}

fn has_read_only(args: &[&str], read_only: &Value) -> bool {
    args.iter().take_while(|&&w| w != "--").any(|w| words(read_only).any(|f| f == *w))
}

/// gen3's second-word test at miss.py:329: `re.fullmatch(r"[a-z][a-z0-9_-]*", word)`.
fn cmd_word(word: &str) -> bool {
    let mut chars = word.bytes();
    chars.next().is_some_and(|b| b.is_ascii_lowercase())
        && chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub(crate) fn explain(
    text: &str,
    lane: &Lane,
    project: Option<&str>,
    settings: &SettingsEngine,
    now: f64,
) -> Result<Option<String>, SettingsError> {
    let text = text.trim();
    let payload = text
        .starts_with('{')
        .then(|| serde_json::from_str::<Value>(text).ok())
        .flatten();
    let tool = payload
        .as_ref()
        .and_then(|p| p["tool_name"].as_str())
        .filter(|s| !s.is_empty());
    let mut cells = Cells::new();
    // Unlike prompt resolve (an unscoped inventory read), an act always uses
    // the seat fence: without a project only shared entries can speak.
    for e in lane
        .candidates()
        .iter()
        .filter(|e| e.injects_into(project, true))
    {
        let declared = routes(&e.keywords);
        let sensed = declared.iter().any(|route| route.starts_with("sensor."));
        for route in declared {
            let entries = cells.entry(route).or_default();
            // A sensor row declares a cell but cannot speak in plain explain.
            if !sensed {
                entries.push(e.as_ref());
            }
        }
    }
    let input = payload
        .as_ref()
        .map(|p| &p["tool_input"])
        .unwrap_or(&Value::Null);
    let cell_keys: BTreeSet<String> = cells.keys().cloned().collect();
    let Some(detected) = stands(tool, input, text, &cell_keys, settings, now)? else {
        return Ok(None);
    };
    if detected.is_empty() {
        return Ok(Some(match tool {
            Some(tool) => format!("fleet store resolve --act: the {tool} act stands in no route cell — no rule binds act.fleet.<verb>, act.cmd.<prog>, act.edit.<glob>, act.spawn or route:arrival.<kind> for it\n"),
            None => "fleet store resolve --act: no fleet verb runs in that command (a verb inside quotes or a heredoc is data), and no act.cmd or act.edit cell matches it\n".into(),
        }));
    }
    let names = detected
        .iter()
        .map(|(route, _)| route.as_str())
        .collect::<Vec<_>>();
    let mut out = format!("routes: {}\n", names.join(", "));
    let cap = size(&settings.get(LINE_CAP, None, now)?.value);
    let mut seen = BTreeSet::new();
    // The route header shows detection order; a brief's own rules speak before
    // the bare spawn's. Sort only the bound rows actually reached.
    for (route, label) in detected
        .iter()
        .filter(|(r, _)| r != "act.spawn")
        .chain(detected.iter().filter(|(r, _)| r == "act.spawn"))
    {
        let Some(entries) = cells.get_mut(&act_route(route)) else {
            continue;
        };
        entries.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| entry_recency(b).total_cmp(&entry_recency(a)))
        });
        for e in entries {
            if seen.insert(e.id.as_str()) {
                let line = fit(
                    &format!("[fleet door] you just ran {label}. {}", rule_line(e)),
                    cap,
                );
                let _ = writeln!(out, "  {route} -> store {}\n    {line}", e.id);
            }
        }
    }
    if seen.is_empty() {
        out.push_str("  no rule declares these routes: add one with `fleet store keywords <id> --add route:<route>`\n");
    }
    Ok(Some(out))
}

fn entry_recency(e: &StoreEntry) -> f64 {
    recency(if e.last_updated.is_empty() {
        &e.stated_ts
    } else {
        &e.last_updated
    })
}

fn rule_line(e: &StoreEntry) -> String {
    let body = if e.gloss.trim().is_empty() {
        e.statement.as_str()
    } else {
        e.gloss.trim()
    };
    let prefix = if e.status == STATUS_PROVISIONAL {
        "[provisional] "
    } else {
        ""
    };
    let tag = match e.entry_type.as_str() {
        "prior" if e.confidence >= 1.0 => "PREMISE ".into(),
        "prior" => format!("PRIOR {:.2} ", e.confidence),
        "heuristic" => "MOVE ".into(),
        "reference" => "REF ".into(),
        "lexicon" => "TERM ".into(),
        "capability" => return format!("{prefix}TOOL {body}"),
        _ => String::new(),
    };
    format!("{prefix}{tag}{}: {body}", e.id)
}

fn fit(text: &str, cap: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.len() <= cap {
        return text;
    }
    let cut = &text[..text.floor_char_boundary(cap.saturating_sub('…'.len_utf8()))];
    let end = cut
        .rfind(' ')
        .filter(|&i| cut[..i].chars().count() > cut.chars().count() / 2)
        .unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end_matches([' ', ',', ';', ':']))
}

fn size(value: &Value) -> usize {
    // The settings catalog validates types and bounds before readback.
    value.as_u64().expect("act integer setting") as usize
}

fn words(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn edit_routes(tool: &str, path: &str, cells: &BTreeSet<String>) -> Vec<Route> {
    if path.is_empty() {
        return Vec::new();
    }
    let base = shell::basename(path.trim_end_matches(['/', '\\']));
    let label = format!(
        "{} {}",
        if tool == "Write" {
            "a write to"
        } else {
            "an edit of"
        },
        if base.is_empty() { path } else { base }
    );
    let low = path.replace('\\', "/").to_lowercase();
    let path: Vec<_> = low.chars().collect();
    cells
        .iter()
        .filter_map(|route| {
            route
                .strip_prefix("act.edit.")
                .filter(|glob| edit_matches(glob, &path))
                .map(|_| (route.clone(), label.clone()))
        })
        .collect()
}

/// Trailing segments unless anchored with `/`. `**/` can include zero
/// segments; `*` and `?` cannot cross `/`. Linear space, no regex backtracking.
fn edit_matches(glob: &str, path: &[char]) -> bool {
    let glob = glob.trim().replace('\\', "/");
    if glob.is_empty() || glob == "/" {
        return false;
    }
    let mut row = vec![false; path.len() + 1];
    let mut next = row.clone();
    let mut chars = glob.chars().peekable();
    if chars.peek() == Some(&'/') {
        row[0] = true;
    } else {
        row[0] = true;
        for (i, c) in path.iter().enumerate() {
            row[i + 1] = *c == '/';
        }
    }
    while let Some(c) = chars.next() {
        next.fill(false);
        if c == '*' {
            let crossed = chars.next_if_eq(&'*').is_some();
            let optional_dir = crossed && chars.next_if_eq(&'/').is_some();
            let mut reach = false;
            for i in 0..=path.len() {
                if i > 0 && ((!crossed && path[i - 1] == '/') || (crossed && path[i - 1] == '\n')) {
                    reach = false;
                }
                if optional_dir {
                    next[i] = row[i] || (reach && path[i - 1] == '/');
                }
                reach |= row[i];
                if !optional_dir {
                    next[i] = reach;
                }
            }
        } else {
            for (i, p) in path.iter().enumerate() {
                next[i + 1] = row[i] && (c == *p || c == '?' && *p != '/');
            }
        }
        std::mem::swap(&mut row, &mut next);
        if !row.iter().any(|m| *m) {
            return false;
        }
    }
    row[path.len()]
}

fn shell_routes(
    command: &str,
    cells: &BTreeSet<String>,
    read_only: &Value,
    depth: usize,
    runners: &Value,
    options: &Value,
    shell_depth: usize,
) -> Option<Vec<Route>> {
    let values = parse_option_values(options);
    let runners: BTreeSet<_> = words(runners).map(str::to_lowercase).collect();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let read = read_local_shell(command, shell_depth)?;
    if read.unread.is_some() {
        return None;
    }
    // Shell-read includes diagnostic commands from substitutions, heredocs,
    // and remote destinations. Store explains definite local route cells only.
    for command in read.commands.iter().filter(|c| c.host.is_none() && matches!(c.origin, "top" | "shell-c") && !c.words.is_empty()) {
        let argv = &command.words;
        if argv[0].dynamic || argv[0].glob {
            return None;
        }
        let program = command.program();
        if matches!(program, "fleet" | "fab") {
            let words = argv;
            let argv: Vec<_> = argv
                .iter()
                .map(|w| if w.dynamic { "" } else { w.text.as_str() })
                .collect();
            let start = past_options(&argv, 0, &values);
            // An expansion where the verb must be is unread, never "no fleet
            // verb runs" (gen3 _verb_routes reads `$VERB` as no route).
            if words.get(start).is_some_and(|w| w.dynamic) {
                return None;
            }
            if !has_read_only(&argv[1..start.min(argv.len())], read_only) {
                if let Some(rest) = argv.get(start..) {
                    fleet_routes(program, rest, read_only, &mut out);
                }
            }
            continue;
        }
        let argv: Vec<_> = argv
            .iter()
            .filter(|w| !w.dynamic)
            .map(|w| w.text.as_str())
            .collect();
        let i = skip_runners(&argv, &runners, &values);
        if i >= argv.len() {
            continue;
        }
        let prog = shell::basename(argv[i]).to_lowercase();
        if prog.contains('.') {
            continue;
        }
        for start in [i + 1, past_options(&argv, i, &values)] {
            let mut route = format!("act.cmd.{prog}");
            let mut label = prog.clone();
            if cells.contains(&route) && seen.insert(route.clone()) {
                out.push((route.clone(), label.clone()));
            }
            for word in argv.iter().skip(start).take(depth.saturating_sub(1)) {
                if word.contains('.') {
                    break;
                }
                let word = word.to_lowercase();
                let _ = write!(route, ".{word}");
                let _ = write!(label, " {word}");
                if cells.contains(&route) && seen.insert(route.clone()) {
                    out.push((route.clone(), label.clone()));
                }
            }
        }
    }
    Some(out)
}

fn past_options(argv: &[&str], program: usize, values: &BTreeMap<String, BTreeSet<&str>>) -> usize {
    let own = shell::basename(argv[program]).to_lowercase();
    let mut i = program + 1;
    while let Some(&word) = argv.get(i).filter(|w| w.starts_with('-')) {
        i += 1;
        if word == "--" {
            break;
        }
        if !word.contains('=')
            && ["*", &own]
                .iter()
                .any(|p| values.get(*p).is_some_and(|opts| opts.contains(word)))
        {
            i += 1;
        }
    }
    i
}

fn leaf(word: &str) -> bool {
    let mut chars = word.bytes();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn fleet_routes(program: &str, argv: &[&str], read_only: &Value, out: &mut Vec<Route>) {
    let Some((&verb, rest)) = argv.split_first() else {
        return;
    };
    if !leaf(verb) || has_read_only(rest, read_only) {
        return;
    }
    let root = format!("act.fleet.{verb}");
    let label = format!("{program} {verb}");
    out.push((root.clone(), label.clone()));
    if let Some(sub) = rest.first().filter(|sub| leaf(sub)) {
        out.push((format!("{root}.{sub}"), format!("{label} {sub}")));
    }
    for (i, &arg) in rest.iter().take_while(|&&arg| arg != "--").enumerate() {
        let Some(arg) = arg.strip_prefix("--") else {
            continue;
        };
        let (flag, value) = arg
            .split_once('=')
            .unwrap_or((arg, rest.get(i + 1).copied().unwrap_or("")));
        if !leaf(flag) {
            continue;
        }
        out.push((format!("{root}.{flag}"), format!("{label} --{flag}")));
        if flag == "kind" && leaf(value) {
            out.push((
                format!("{root}.{value}"),
                format!("{label} --{flag} {value}"),
            ));
        }
    }
}

fn brief_routes(
    tool: &str,
    description: &str,
    prompt: &str,
    message: &str,
    head: usize,
    kinds: &Value,
    cones: &Value,
) -> Vec<Route> {
    // Gen3 falls through to the brief reader for non-edit, non-shell tools;
    // only SendMessage uses its message instead of the spawn-shaped input.
    let (description, prompt, mut detected) = if tool == "SendMessage" {
        ("", message, Vec::new())
    } else {
        (
            description,
            prompt,
            vec![("act.spawn".into(), "an Agent spawn".into())],
        )
    };
    let tokens = |text: &str| {
        text.to_lowercase()
            .split(|c: char| !c.is_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    };
    let start = tokens(&format!(
        "{} {}",
        description,
        prompt
            .split_whitespace()
            .take(head)
            .collect::<Vec<_>>()
            .join(" ")
    ));
    let mut all = tokens(prompt);
    all.extend(start.iter().cloned());
    for (kind, vocab) in words(kinds).filter_map(|line| line.split_once(':')) {
        let kind = kind.trim().to_lowercase();
        let (kind, haystack) = match kind.split_once('@') {
            Some((kind, "all")) => (kind, &all),
            Some(_) => continue,
            None => (kind.as_str(), &start),
        };
        if vocab
            .split('|')
            .any(|w| haystack.contains(&w.trim().to_lowercase()))
        {
            detected.push((format!("act.brief.{kind}"), format!("a {kind} brief")));
        }
    }
    let read = detected.iter().any(|(r, _)| r == "act.brief.read");
    let build = detected.iter().any(|(r, _)| r == "act.brief.build");
    if (!read || build) && names_cone(&format!("{description}\n{prompt}"), cones) {
        detected.push(("act.brief.change".into(), "a change brief".into()));
    }
    detected
}

fn names_cone(text: &str, cones: &Value) -> bool {
    let text = text.to_lowercase();
    words(cones)
        .map(|c| c.trim().to_lowercase())
        .filter(|c| !c.is_empty())
        .any(|c| {
            text.match_indices(&c).any(|(i, _)| {
                let boundary = |c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-');
                text[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|x| x != '.' && boundary(x))
                    && (c.ends_with('/') || text[i + c.len()..].chars().next().is_none_or(boundary))
            })
        })
}
