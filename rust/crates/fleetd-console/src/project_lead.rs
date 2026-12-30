
use crate::decisions::DecisionStore;
use crate::press::{form, END};
use crate::render::esc;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const ROUTE: &str = "/api/owner/projects/lead";
const ACCOUNT: &str = "/api/owner/projects/account";
/// Where the offer goes on a project's page; crate::http puts it there for the signed-in owner only.
pub(crate) const HERE: &str = "<!--project-lead-->";
/// The add's word for Claude Code.
const CLAUDE: &str = "claude";
const INSTALL: &str = "https://github.com/akapug/fleet/blob/main/docs/install.md";

fn verb(store: &DecisionStore, words: &[&str]) -> Result<(i64, String), String> {
    let run = store.seat_verb().ok_or("this door has no seat verb bound")?;
    run(words).ok_or_else(|| "the command did not answer in time, so its outcome is not known. Look at Agents before pressing again".to_owned())
}

fn folder(store: &DecisionStore, project: &str) -> Option<String> {
    let (registry, _) = crate::backing::read_json_document(&store.global_dir().join("registry.json"), 8 << 20).ok()?;
    registry["projects"][project]["path"].as_str().map(str::to_owned)
}

type Agents = Vec<(String, Map<String, Value>)>;

/// Every agent's record that reads, by name.
pub(crate) fn records(store: &DecisionStore) -> Result<BTreeMap<String, Map<String, Value>>, String> {
    let global = store.global_dir();
    let register = fleetd_seats::record::Register::new(store.state_root().join("seats"), global.join("seats")).with_global_dir(global);
    let names = register.names().map_err(|e| e.to_string())?;
    Ok(names.into_iter().filter_map(|name| { let record = register.peek_map(&name).ok().flatten()?; Some((name, record)) }).collect())
}

/// The project's agents, by name and record.
fn agents(store: &DecisionStore, project: &str) -> Result<Agents, String> {
    Ok(records(store)?.into_iter().filter(|(_, record)| record.get("project").and_then(Value::as_str) == Some(project)).collect())
}

/// The agent programs `fleet seat add` has a line for, and those of them it finds on this computer, in its order.
fn programs(store: &DecisionStore) -> Result<(Vec<String>, Vec<String>), String> {
    let all = fleetd_seats::agent_programs(store.global_dir())?;
    let found = all.iter().filter(|(_, here)| *here).map(|(program, _)| program.clone()).collect();
    Ok((all.into_iter().map(|(program, _)| program).collect(), found))
}

fn called(program: &str) -> &str {
    if program == CLAUDE { "Claude Code" } else { program }
}

/// The agent an earlier press added: it is named for the project and a program.
fn own<'a>(agents: &'a Agents, project: &str, all: &[String]) -> Option<&'a (String, Map<String, Value>)> {
    agents.iter().find(|(name, _)| all.iter().any(|program| *name == format!("{project}-{program}")))
}

fn add_words<'a>(program: &'a str, seat: &'a str, project: &'a str, at: &'a str) -> Vec<&'a str> {
    let mut words = vec!["seat", "add", seat, "--project", project, "--cwd", at, "--role", "lead", "--with-rights"];
    // Named, so a name that another program's model also answers to picks no other. Claude Code's name says it by itself,
    // and only then does the add keep where it found it.
    if program != CLAUDE { words.extend(["--cli", program]); }
    words
}

/// The first of `found` the add can take, the agent's name and what its preview says. Err: the first refusal, in the verb's words.
fn choose<'a>(store: &DecisionStore, project: &str, at: &str, found: &'a [String]) -> Result<(&'a str, String, String), String> {
    let mut first = None;
    for program in found {
        let seat = format!("{project}-{program}");
        let mut words = add_words(program, &seat, project, at);
        words.push("--dry-run");
        match verb(store, &words)? {
            (0, said) => return Ok((program, seat, said)),
            (_, said) => { first.get_or_insert(said); }
        }
    }
    Err(first.unwrap_or_default())
}

/// What he decides by: the program, and out of the preview's lines the model, the room and the rights. The folder is said
/// above. Where he picks the program (None), it and its model are left to the pick.
fn taken(preview: &str, program: Option<&str>) -> String {
    let mut shown: Vec<String> = program.map(|p| format!("Program: {}", called(p))).into_iter().collect();
    for line in preview.lines().filter_map(|line| line.strip_prefix("  ")) {
        let line = line.rsplit_once(" (--").map_or(line, |(words, _)| words);
        let line = line.strip_prefix("--").unwrap_or(line);
        let value = |key: &str| line.strip_prefix(key).map(|rest| rest.split(':').next().unwrap_or(rest));
        if let Some(model) = value("model ").filter(|_| program.is_some()) { shown.push(format!("Model: {model}")); }
        if let Some(room) = value("room ") { shown.push(format!("Room: {room}")); }
        if let Some(rest) = line.strip_prefix("role lead ") {
            // A right it gets is always said, in the chart's plain words where it has them.
            shown.push(match rest.strip_prefix("gives its key ").map(|r| r.split(" (").next().unwrap_or(r)) {
                Some(rights) => format!("It may also: {}", rights.split(", ").map(|r| fleetd_seats::right_in_plain_words(r).unwrap_or(r)).collect::<Vec<_>>().join("; ")),
                None if rest.starts_with("brings no rights") => "Rights: no more than every agent has".to_owned(),
                None => format!("Rights: {rest}"),
            });
        }
    }
    shown.iter().map(|line| format!("<li>{}</li>", esc(line))).collect()
}

fn press(project: &str, fields: &str, words: &str) -> String {
    format!(r#"{}{fields}<button>{}</button>{END}"#, form(ROUTE, &format!("project-lead:{project}"), &json!({"name": project})), esc(words))
}

/// The field where he picks the program; the one the page was drawn for stands first chosen.
fn pick(found: &[String], chosen: &str) -> String {
    let options: String = found.iter().map(|program| format!(r#"<option value="{}"{}>{}</option>"#,
        esc(program), if program == chosen { " selected" } else { "" }, esc(called(program)))).collect();
    format!(r#"<label>Program<select name="program">{options}</select></label>"#)
}

fn none_here(all: &[String]) -> String {
    let others: Vec<&str> = all.iter().filter(|p| *p != CLAUDE).map(String::as_str).collect();
    let others = if others.is_empty() { String::new() } else { format!(" or another agent program Fleet runs ({})", esc(&others.join(", "))) };
    format!(r#"No agent program is installed on this computer: install Claude Code{others}, then open this page again (<a href="{INSTALL}">how to install</a>)."#)
}

/// What `fleet projects account` says to `ask`, without the words that are for its command line.
fn account_says(store: &DecisionStore, project: &str, ask: &str, apply: bool) -> Result<Vec<String>, String> {
    let run = store.project_account().ok_or("this door has no projects command bound")?;
    let request = Map::from_iter([("name".to_owned(), json!(project)), ("ask".to_owned(), json!(ask)), ("apply".to_owned(), json!(apply))]);
    let answer = run("account", request)?;
    Ok(answer["lines"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .filter(|line| !line.contains("say it again with --apply"))
        .map(|line| line.trim().trim_start_matches("fleet projects account: ").to_owned()).collect())
}

/// The closed line under the offer: who pays for the project's agents. It says what a press would do before the press; a
/// key is typed at the command only, and signing in stays in the agent's window.
fn payer(store: &DecisionStore, project: &str, at: &str) -> String {
    let body = match fleetd_seats::ownaccount::of(store.global_dir(), at) {
        Err(why) => format!("<p>{}</p>", esc(&why)),
        Ok(own) => {
            let (ask, word) = if own.is_some() { ("shared", "Go back to this Fleet's account") } else { ("sign-in", "Give it its own account") };
            let Ok(says) = account_says(store, project, ask, false) else { return String::new() };
            let says: String = says.iter().map(|line| format!("<li>{}</li>", esc(line))).collect();
            let key = if own.as_ref().is_some_and(|own| own.key.is_some()) { String::new() } else {
                format!("<p>An API key is not typed on a page. On this computer, <code>fleet projects account {} --api-key --apply</code> asks for it.</p>", esc(project))
            };
            format!(r#"<ul>{says}</ul>{}<button>{}</button>{END}{key}<p>This is for agents that run Claude Code here. Others keep the sign-in they have.</p>"#,
                form(ACCOUNT, &format!("project-account:{project}"), &json!({"name": project, "ask": ask})), esc(word))
        }
    };
    format!("<details><summary>Somebody else pays for this project</summary>{body}</details>")
}

/// The press under that line. Ok is what was done, in the verb's words.
pub(crate) fn post_account(store: &DecisionStore, project: &str, ask: &str) -> Result<String, String> {
    Ok(account_says(store, project, ask, true)?.join("\n"))
}

/// The part of a project's page about its first agent: the offer while it has none, what holds it back while it is added and
/// not started, and where it waits for him or has not been heard from (`unheard`: chat has no agent of that name yet). Nothing
/// otherwise. With it, the agent not yet at work and what it reads messages after.
pub(crate) fn offer(store: &DecisionStore, project: &str, unheard: impl Fn(&str) -> bool) -> (String, Option<(String, &'static str)>) {
    let nothing = (String::new(), None);
    let (Some(at), Ok(agents), Ok((all, found))) = (folder(store, project), agents(store, project), programs(store)) else { return nothing };
    let mut pending = None;
    let body = match own(&agents, project, &all) {
        None if !agents.is_empty() => return nothing,
        None if found.is_empty() => format!("<p>{}</p>", none_here(&all)),
        None => match choose(store, project, &at, &found) {
            Err(why) => format!("<p>An agent cannot be added here: {}</p>", esc(&why)),
            Ok((_, _, preview)) if preview.lines().next().is_some_and(|l| l.ends_with(" on headless")) =>
                "<p>This computer has no tmux and no Orca, so an agent here would have no window to sign in at. Install tmux, then open this page again.</p>".to_owned(),
            Ok((program, seat, preview)) => {
                let picks = found.len() > 1;
                let who = if picks { "an agent".to_owned() } else { esc(&seat) };
                let field = if picks { pick(&found, program) } else { String::new() };
                format!("<p>Fleet adds {who}, the lead of this project, working in {}, and starts it. You sign in in its own window.</p><details><summary>What it takes</summary><ul>{}</ul></details>{}",
                    esc(&at), taken(&preview, (!picks).then_some(program)), press(project, &field, "Add its lead"))
            }
        },
        Some((seat, record)) if fleetd_seats::record::never_started(record) => {
            pending = Some((seat.clone(), "started"));
            let word = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
            // Claude Code asks once per folder whether to trust it, and only he may answer. A project with an account of its
            // own starts its agents on that account's folder, whatever the record says.
            let own = fleetd_seats::ownaccount::of(store.global_dir(), &at).ok().flatten();
            let home = own.map_or_else(|| word("config_home").to_owned(), |own| own.home.display().to_string());
            let first = if home.is_empty() || word("harness") != "claude-native" { String::new() } else {
                // The browser decodes HTML before the shell reads the copied command.
                let path = |word: &str| esc(&format!("'{}'", word.replace('\'', r"'\''")));
                format!("<p>Before its first start, on this computer run <code>cd {} &amp;&amp; CLAUDE_CONFIG_DIR={} claude</code>, say yes to trusting the folder, sign in, and leave with <code>/exit</code>.</p>",
                    path(word("worktree")), path(&home))
            };
            format!("<p>{} is added, not started.</p>{first}{}", esc(seat), press(project, "", "Start it"))
        }
        Some((seat, record)) => {
            let waits = store.waits_in_window(seat);
            // A program with no hooks, at its own sign-in page, is seen by neither: it is on no list of chat until it says something.
            if !waits && !unheard(seat) { return nothing; }
            pending = Some((seat.clone(), "checked in from its window"));
            let how = if record.get("pane_host").and_then(Value::as_str) == Some("tmux") {
                format!("On this computer run <code>tmux attach -t seat-{}</code>.", esc(seat))
            } else { "Open its window on this computer.".to_owned() };
            let is = if waits { "waits for your sign-in or answer in its window." } else { "is started and has said nothing yet. If it asks you to sign in, do that in its window." };
            format!(r#"<p><a href="/seats?seat={0}">{1}</a> {is} {how}</p>"#, crate::pages_b2::qenc(seat), esc(seat))
        }
    };
    let pays = if found.iter().any(|program| program == CLAUDE) { payer(store, project, &at) } else { String::new() };
    (format!(r#"<h2>Its lead</h2><div class="presses">{body}{pays}</div>"#), pending)
}

/// The press: add the lead and make it the team's, or only start the one added before. Ok is what was done; Err is why not,
/// in the verbs' own words.
pub(crate) fn post(store: &DecisionStore, project: &str, program: &str) -> Result<String, String> {
    let at = folder(store, project).ok_or_else(|| format!("No project here is named {project}."))?;
    let agents = agents(store, project)?;
    let (all, mut found) = programs(store)?;
    let (seat, added) = match own(&agents, project, &all) {
        Some((seat, record)) if fleetd_seats::record::never_started(record) => (seat.clone(), String::new()),
        _ if !agents.is_empty() => return Err(format!("{project} has an agent already. Nothing was changed.")),
        _ => {
            if !program.is_empty() {
                found.retain(|p| p == program);
                if found.is_empty() { return Err(format!("{program} is not an agent program found on this computer. Nothing was changed.")); }
            }
            if found.is_empty() { return Err("No agent program is installed on this computer. Nothing was changed.".to_owned()); }
            let (program, seat, _) = choose(store, project, &at, &found)?;
            let (rc, said) = verb(store, &add_words(program, &seat, project, &at))?;
            if rc != 0 { return Err(said); }
            // The team says who makes its model, as the record the add wrote does.
            let family = self::agents(store, project)?.iter().find(|(name, _)| *name == seat)
                .and_then(|(_, record)| record.get("family")?.as_str().map(str::to_owned)).unwrap_or_else(|| program.to_owned());
            let led = crate::owner_writes_b2::make_lead(store, project, &seat, &family).map_or_else(|why| format!(" It does not lead the team yet: {why}"), |()| String::new());
            (seat, led)
        }
    };
    match verb(store, &["seat", "start", &seat])? {
        (0, _) => Ok(format!("{seat} is started.{added}")),
        // Known on a new folder, and no fault: the page read after this answer stands the step he takes under it.
        (_, why) if why.contains(fleetd_seats::TRUST_STOP) => Ok(format!("{seat} is added. One step is left before it starts, shown above.{added}")),
        (_, why) => Err(format!("{seat} is added, not started: {why}{added}")),
    }
}
