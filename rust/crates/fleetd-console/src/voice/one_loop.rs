
use super::answers::{emit_returning_answer, watch};
use super::call_record::{CallTurn, HeardState, TurnSource};
use super::call_sheet::CallSheetStore;
use super::front::{FrontRuntime, VoiceLookups};
use super::heard::{tells_news, waits_out, CallKey, SaidNear, BROKE_OFF};
use super::her_words::{handed_on_by_her, offers_to_ask, only_says_she_looks, promises_later, promises_lookup_or_check, Sentences};
use super::names::{compact_alnum, discover_projects, spoken_project_name, NAME_PARTS};
use super::outgoing::{of_card, why_not, Given, Giving, HELD, NO_WAY};
use super::say::{append_triage_ledger, say_front_spoken, Ran, PLAIN_FAILURE_LINE};
use super::settings::FrontConfig;
use super::stream::{chat_body, llm_request_target, stream_chat, LlmPriority, Piece};
use super::text::{clip_chars, normalize_sentence, unsaid_in, without_secrets};
use super::turn::Turn;
use fleetd_chat::store::{slug, ChatStore, DM_PREFIX};
use fleetd_infra::child::capped_and_ended;
use fleetd_infra::regex::{python, Captures, Regex};
use fleetd_infra::time::{parse_ts_epoch, UtcTimestamp, Zone};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How often one turn may run commands.
const ROUNDS: usize = 6;
const AT_ONCE: usize = 10;
/// A command that takes longer is ended and told as not answered.
const COMMAND_LIMIT: Duration = Duration::from_secs(10);
const GUARD_LIMIT: Duration = Duration::from_secs(3);
const OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// What the model reads of one round, shared by its commands, and of one command at most.
const ROUND_CHARS: usize = 24_000;
const OUTPUT_CHARS: usize = 6_000;
/// So much of a line is left at least when all that matched are to stand there.
const LINE_CHARS: usize = 110;
/// What stays in the talk of a command's output, and of one with two turns of his behind it: "go on" needs no second look.
const KEPT_CHARS: usize = 900;
const OLDER_KEPT_CHARS: usize = 160;
/// No rule about length: only an end for a model that never stops.
const MAX_TOKENS: usize = 1_200;
const WRITES_FOR: Duration = Duration::from_secs(120);
const HOLDS_THE_OTHERS: Duration = Duration::from_secs(3);
/// So many words of hers that stood in this call before are no phrase any more, but the answer to other words of his.
const SAID_BEFORE_WORDS: usize = 5;
/// So many commands of one earlier turn, all of them again, are more likely copied than meant.
const SAME_COMMANDS: usize = 3;
/// The longest name in her list has so many words.
const NAME_WORDS: usize = 8;
/// How often one turn may be asked once more for what was not read out.
const ASKED_AGAIN: usize = 2;
/// How many more commands she may try in one turn once one was refused or did not answer; one that answers clears it.
const TRIES: usize = 2;
/// What is kept of an answer of hers with two turns of his behind it.
const OLDER_CHARS: usize = 260;
/// Said by the program when a command came with no word before it and takes longer than this: her answer comes about half a
/// second after what it prints.
const LET_ME_LOOK: &str = "Let me look.";
const LOOKS_FOR: Duration = Duration::from_millis(1_500);
/// Where the page names the man she speaks to.
const HIS_NAME: &str = "HIS NAME";
const SENT_AND_LOST: &str = "It is sent, but I lost my words for a moment.";
const NO_COMMAND: &str = "no command came with that. Call run now.";
const STILL_OUT: &str = "[no answer from this one so far. Tell him what the others say, and in a few words what you could not see.]";
const NOTHING_WENT: &str = "nothing was sent to anybody in this turn, so that sentence and what came after it were not read out. Send it now with fleet dm AGENT 'TEXT', or say it as it is.";
const NOT_GIVEN_ON: &str = "he wants somebody to be told or asked, and nothing was sent. Send it now with fleet dm AGENT 'TEXT'. When you do not know whose it is, AGENT is lead.";
const SENT_BEFORE: &str = "not sent yet: this went out for other words of his. If his words now want it sent, send it again.";
const NO_ANSWER: &str = "Say your answer now, in plain sentences, from what the commands printed.";

/// The commands that only read, and how many words may follow: `fleet seat mood NAME` reads, `fleet seat mood set WORD` writes,
/// and so does `fleet projects say NAME SENTENCE`. What is not here is not run: a child of the console passes no agent's hook by
/// itself, and that hook lets writes through which only a key's own rights stop.
const READS: &[(&str, usize)] = &[
    ("fleet seat mood", 1), ("fleet seat list", 0), ("fleet seat board", 0), ("fleet seat helpers", 1), ("fleet seat who", 1), ("fleet team", 1),
    ("fleet projects", 0), ("fleet projects list", 1), ("fleet projects say", 1), ("fleet capacity board", 0), ("fleet q", MANY), ("fleet land where", MANY),
    ("fleet decide list", 0), ("fleet decide show", 1), ("fleet chat rooms", 0), ("fleet chat read", 0), ("fleet chat search", MANY), ("fleet store search", MANY),
    ("fab task show", 1), ("fab task list", 0), ("fab task health", 0), ("fab capacity", 0), ("fab node status", 1), ("fab job list", 0), ("fab job get", 1),
    ("fab release follow status", 0), ("fab release proofs", 0), ("cv search", MANY),
];
const MANY: usize = 40;
/// The options that choose what is read. One that names a key, a seat, a socket or a file to write is not among them.
const OPTIONS: &[&str] = &[
    "--all", "--all-projects", "--comments", "--failed", "--full", "--help", "--hours", "--id", "--json", "--last", "--limit", "--open", "--owner", "--places", "--project", "--room", "--running", "--seat", "--since",
];
/// Of these the next word is their value.
const WITH_VALUE: &[&str] = &["--hours", "--id", "--last", "--limit", "--owner", "--project", "--room", "--seat", "--since"];
const FAB_LOGIN: &str = "voice-fab-client";
const NO_FAB_LOGIN: &str = "not run: the voice has no fab login yet";

#[derive(Debug)]
enum Filter {
    /// The lines that hold the pattern or, turned round, that do not; with `only` the matches themselves, with `count` how many
    /// lines. Case does not count.
    Grep { pattern: Regex, without: bool, only: bool, count: bool },
    Head(usize),
    Tail(usize),
    Count,
}

#[derive(Debug)]
struct Run {
    argv: Vec<String>,
    filters: Vec<Filter>,
}

/// The parts of `line` between bars that stand in no quotes.
fn parts(line: &str) -> Vec<&str> {
    let (mut out, mut from, mut quote) = (Vec::new(), 0, None);
    for (at, c) in line.char_indices() {
        match quote {
            Some(q) => quote = Some(q).filter(|q| *q != c),
            None if matches!(c, '"' | '\'') => quote = Some(c),
            None if c == '|' => {
                out.push(&line[from..at]);
                from = at + 1;
            }
            None => {}
        }
    }
    out.push(&line[from..]);
    out
}

/// A command line of the model as what is run, or why it is not.
fn plan(line: &str) -> Result<Run, String> {
    let split = |part: &str| fleetd_seats::recipe::split_words(part).map_err(|why| format!("not run: {why}"));
    let mut all = parts(line).into_iter();
    let mut argv = split(all.next().unwrap_or_default())?;
    argv.retain(|word| word != "2>&1" && word != "2>/dev/null");
    if argv.iter().any(|word| matches!(word.as_str(), ";" | "&&" | "&" | ">" | ">>" | "<")) {
        return Err("not run: this is no shell. One command in each call of run; several calls run side by side.".to_owned());
    }
    let said = argv.join(" ");
    let filters = all.map(|part| filter(&split(part)?)).collect::<Result<Vec<_>, _>>()?;
    // The help of a group of commands lists them and does nothing: "fleet --help", "fleet seat --help".
    if argv.last().is_some_and(|word| word == "--help") && argv.len() > 1 && READS.iter().any(|(verb, _)| verb.split(' ').zip(&argv[..argv.len() - 1]).filter(|(a, b)| a == b).count() == argv.len() - 1) {
        return Ok(Run { argv, filters });
    }
    let verb = READS.iter().filter(|(verb, _)| argv.iter().map(String::as_str).take(verb.split(' ').count()).eq(verb.split(' '))).max_by_key(|(verb, _)| verb.len());
    let Some((verb, most)) = verb else {
        return Err(format!("not run: {} is not among the commands the voice may run yet. It can only read.", clip_chars(&said, 80)));
    };
    let (mut rest, mut words) = (argv[verb.split(' ').count()..].iter(), 0);
    while let Some(word) = rest.next() {
        if word == "--" {
            words += rest.len();
            break;
        }
        if word.starts_with('-') {
            let name = word.split_once('=').map_or(word.as_str(), |(name, _)| name);
            // Elsewhere it may name whom a command speaks for; in these it chooses whose rows are read.
            if !OPTIONS.contains(&name) || name == "--seat" && !matches!(*verb, "fleet chat search" | "fleet q" | "fleet capacity board") {
                return Err(format!("not run: {verb} is not run with {name} by the voice."));
            }
            let value = word.split_once('=').map(|(_, value)| value).or_else(|| WITH_VALUE.contains(&name).then(|| rest.next().map_or("", String::as_str)));
            if name == "--room" && value.is_some_and(|room| slug(room).starts_with(DM_PREFIX)) {
                return Err("not run: private talk is not read by the voice.".to_owned());
            }
        } else {
            words += 1;
        }
    }
    if words > *most || *most == 1 && argv.iter().any(|word| matches!(word.as_str(), "set" | "kudos")) {
        return Err(format!("not run: with these words {verb} changes something, or means nothing."));
    }
    Ok(Run { argv, filters })
}

fn filter(words: &[String]) -> Result<Filter, String> {
    let (options, rest): (Vec<&str>, Vec<&str>) = words.iter().skip(1).map(String::as_str).partition(|w| w.starts_with('-') && w.len() > 1);
    let count = || options.iter().chain(&rest).find_map(|w| w.trim_start_matches(['-', 'n']).parse().ok()).unwrap_or(10);
    match words.first().map(String::as_str) {
        Some("grep" | "egrep") if rest.len() == 1 && options.iter().all(|o| o[1..].chars().all(|c| "iEFocv".contains(c))) => {
            let has = |c: char| options.iter().any(|o| o.contains(c));
            let said = match rest[0] {
                words if has('F') => words.chars().flat_map(|c| c.is_ascii_punctuation().then_some('\\').into_iter().chain([c])).collect(),
                words => words.replace("\\|", "|"),
            };
            let pattern = python(&format!("(?i){said}")).map_err(|why| format!("not run: the pattern does not read ({why})."))?;
            Ok(Filter::Grep { pattern, without: has('v'), only: has('o'), count: has('c') })
        }
        Some("head") => Ok(Filter::Head(count())),
        Some("tail") => Ok(Filter::Tail(count())),
        Some("wc") => Ok(Filter::Count),
        _ => Err("not run: behind a bar stands only grep with one pattern, head, tail or wc -l.".to_owned()),
    }
}

impl Filter {
    fn on(&self, text: &str) -> String {
        let lines: Vec<&str> = text.lines().collect();
        let kept: Vec<&str> = match self {
            Self::Grep { pattern, without, only, count } => {
                let (all, kept) = (lines.len(), lines.into_iter().filter(|line| pattern.is_match(line) != *without));
                if *count {
                    return kept.count().to_string();
                }
                let kept: Vec<&str> = if *only && !*without { kept.flat_map(|line| pattern.find_iter(line).map(|m| m.as_str())).collect() } else { kept.collect() };
                if kept.is_empty() {
                    return format!("[none of its {all} lines holds that]");
                }
                kept
            }
            Self::Head(n) => lines.into_iter().take(*n).collect(),
            Self::Tail(n) => lines[lines.len().saturating_sub(*n)..].to_vec(),
            Self::Count => return lines.len().to_string(),
        };
        kept.join("\n")
    }
}

/// Asks the hook that stands before every command of an agent (`fleetc hook --event PreToolUse`), as the agent `seat`. No
/// answer is a no.
fn guard_lets(hook: &Path, seat: &str, line: &str, folder: Option<&Path>) -> Result<(), String> {
    let ask = json!({"session_id": seat, "cwd": folder.unwrap_or(Path::new("/")), "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "voice", "tool_input": {"command": line}}).to_string();
    let mut command = Command::new(hook);
    command.args(["hook", "--event", "PreToolUse"]).env("FLEET_CHAT_NAME", seat).env_remove("FLEETD_KEY_FILE");
    let got = capped_and_ended(&mut command, Some(ask.as_bytes()), GUARD_LIMIT, 64 * 1024).map_err(|e| format!("not run: the guard of agents did not answer ({e})."))?;
    let said = got.out_text();
    let word = serde_json::from_str::<Value>(said.trim()).ok().and_then(|v| v.pointer("/hookSpecificOutput/permissionDecision")?.as_str().map(str::to_owned));
    match got.code() {
        Some(0) if said.trim().is_empty() || word.as_deref() == Some("allow") => Ok(()),
        Some(0) => Err("not run: the guard of agents did not allow it.".to_owned()),
        Some(2) => Err(format!("not run: {}", clip_chars(got.err_text().trim(), 400))),
        _ => Err("not run: the guard of agents did not answer.".to_owned()),
    }
}

/// The checkout a command runs in, for `fab` answers nothing outside a registered project's: that of the project the fleet's
/// lead leads, else the first there is.
fn folder(store: &ChatStore, lead: &str) -> Option<PathBuf> {
    let (registry, _) = crate::backing::read_json_document(&store.fleet_global().join("registry.json"), 8 << 20).ok()?;
    let (his, others): (Vec<_>, Vec<_>) = discover_projects(store, lead).into_values().filter(|p| !p.retired).partition(|p| p.leads.iter().any(|l| l == lead));
    his.iter().chain(&others).filter_map(|p| registry["projects"][&p.name]["path"].as_str()).map(PathBuf::from).find(|path| path.join(".git").exists())
}

/// What is planned as a program of the agent `seat`, with that agent's own key where it has one and never with another. What asks
/// fabd goes with the voice's own login: without one, fab would take the login of the folder it runs in, which every agent shares
/// and which writes.
fn command(run: &Run, seat: &str, global: &Path, folder: Option<&Path>) -> Result<Command, String> {
    let mut command = Command::new(&run.argv[0]);
    command.env("FLEET_CHAT_NAME", seat).env("CV_FROZEN", "1").env_remove("FLEETD_KEY_FILE");
    for name in ["FABD_CLIENT_ROOT", "FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"] {
        command.env_remove(name);
    }
    let key = global.join("keys").join(format!("{seat}.json"));
    if key.is_file() {
        command.env("FLEETD_KEY_FILE", key);
    }
    let mut words: Vec<&OsStr> = run.argv[1..].iter().map(OsStr::new).collect();
    let login = global.join(FAB_LOGIN);
    // The records of tasks and releases are fleetd's: these two go with the agent's key.
    if run.argv[0] == "fab" && !matches!(run.argv.get(1).map(String::as_str), Some("task" | "release")) {
        if !login.join("fabd-client.json").is_file() {
            return Err(NO_FAB_LOGIN.to_owned());
        }
        command.env("FABD_CLIENT_ROOT", &login);
        // With --project, `fab job list` takes that project's login before the one of the environment; a login named on the line goes before both.
        if words[0] == "job" {
            words.splice(2..2, [OsStr::new("--client-root"), login.as_os_str()]);
        }
    }
    command.args(words);
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    Ok(command)
}

/// Runs what is planned, once the guard of agents let it.
fn run(run: &Run, line: &str, seat: &str, global: &Path, folder: Option<&Path>) -> Result<String, String> {
    let hook = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("fleetc"))).unwrap_or_else(|| PathBuf::from("fleetc"));
    let mut command = command(run, seat, global, folder)?;
    guard_lets(&hook, seat, line, folder)?;
    let got = capped_and_ended(&mut command, None, COMMAND_LIMIT, OUTPUT_BYTES).map_err(|e| format!("not run: {e}"))?;
    match got.code() {
        Some(0) => Ok(got.out_text()),
        Some(code) => Err(format!("ended with {code}: {}", clip_chars([got.err_text(), got.out_text()].join("\n").trim(), 600))),
        None => Err(format!("no answer in {} seconds.", COMMAND_LIMIT.as_secs())),
    }
}

/// Of a long output its start and more of its end, for the newest stands there. Of one that was searched every line that matched
/// stays, each one shorter.
fn clip_output(text: &str, room: usize, searched: bool) -> String {
    let long = |text: &str| text.chars().count().checked_sub(room).filter(|over| *over > 0);
    let shorter = (searched && long(text).is_some()).then(|| {
        let most = LINE_CHARS.max((room / text.lines().count().max(1)).saturating_sub(3));
        text.lines().map(|line| clip_chars(line, most)).collect::<Vec<_>>().join("\n")
    });
    let text = shorter.as_deref().unwrap_or(text).trim_end();
    let Some(over) = long(text) else { return text.to_owned() };
    let head: String = text.chars().take(room * 3 / 10).collect();
    let tail: String = text.chars().skip(over + head.chars().count()).collect();
    format!("{head}\n[{over} characters are left out here; ask again with | grep WORD, --limit or a shorter --since]\n{tail}")
}

/// One that names another zone stands as it is.
fn on_his_clock(text: &str) -> String {
    let times = python(r"(?:(\d{4})-)?\b(\d\d-\d\d)([T ])(\d\d:\d\d)(?::\d\d(?:\.\d+)?)?(Z|[+-]\d\d:?\d\d)?\b");
    let (Ok(times), Ok(zone), Ok(now)) = (times, Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles"), UtcTimestamp::now().ok_or(())) else { return text.to_owned() };
    let now = now.unix_parts().0;
    let (this_year, ..) = Zone::utc().date_at(now);
    times.replace_all(text, |found: &Captures| {
        let part = |n: usize| found.get(n).map(|m| m.as_str());
        let utc = part(5).map_or(part(3) == Some("T"), |zone| matches!(zone, "Z" | "+00:00" | "+0000"));
        // Without its year it is the one nearest to now.
        let years = part(1).and_then(|y| y.parse().ok()).map_or(this_year - 1..=this_year + 1, |year: i64| year..=year);
        let at = years.filter_map(|year| parse_ts_epoch(&format!("{year:04}-{}T{}:00Z", part(2)?, part(4)?))).map(|at| at as i64).min_by_key(|at| (at - now).abs());
        at.filter(|_| utc).map_or_else(|| found[0].to_owned(), |at| zone.day_clock(at, zone.date_at(now)))
    }).into_owned()
}

/// The tasks most rows of a search name: a row is as old as it is, and the newest word on a piece of work stands in its task.
fn tasks_named(rows: &str) -> Option<String> {
    let mut named: HashMap<&str, (usize, usize)> = HashMap::new();
    for found in python(r"\btask/\d+").ok()?.find_iter(rows) {
        let one = named.entry(found.as_str()).or_default();
        *one = (one.0 + 1, found.start());
    }
    let mut named: Vec<_> = named.into_iter().collect();
    named.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let (first, _) = named.first()?;
    let all: Vec<&str> = named.iter().take(2).map(|(task, _)| *task).collect();
    Some(format!("[these rows name {}; they may be hours old. The newest word: fab task show {first} --comments | tail -4]", all.join(" and ")))
}

/// She says that something went out or will go out, and nothing of hers did.
fn not_sent(sentence: &str, asked_in_call: bool) -> bool {
    let words = normalize_sentence(sentence);
    // "If you want the lead to have it, say so and I'll pass it along."
    if offers_to_ask(sentence) || words.starts_with("if you ") || words.contains(" if you want") {
        return false;
    }
    // "I'll make sure the lead knows."
    let sure = words.split("make sure ").nth(1).is_some_and(|rest| !["to ", "you ", "i "].iter().any(|own| rest.starts_with(own))) && ["i will make sure ", "ill make sure "].iter().any(|will| words.contains(will));
    // "The lead has it.", "Both have it.", and the page's own sentence of a card he decided.
    let has = words.ends_with(" has it") || words.contains(" has your word on it") || words.ends_with(" have it") && !["you have it", "i have it", "we have it"].iter().any(|own| words.ends_with(own));
    if sure || has && !asked_in_call {
        return true;
    }
    handed_on_by_her(sentence).map_or_else(|| promises_later(sentence), |before| !(before && asked_in_call))
}

/// `fleet dm AGENT 'TEXT'`: whom she writes to, and what. An apostrophe in the text breaks none.
fn letter(line: &str) -> Option<Result<(String, String), String>> {
    let rest = line.trim().strip_prefix("fleet dm")?;
    let quote = |c: char| matches!(c, '"' | '\'');
    let rest = rest.strip_prefix(char::is_whitespace)?.trim();
    let (to, text) = match rest.strip_prefix(quote).and_then(|name| name.split_once(quote)) {
        Some((name, text)) => (name, text),
        None => rest.find(quote).filter(|at| rest[..*at].ends_with(char::is_whitespace)).map(|at| rest.split_at(at)).or_else(|| rest.split_once(char::is_whitespace)).unwrap_or((rest, "")),
    };
    let (to, text) = (to.trim(), text.trim());
    // A long letter stands shortened in the talk, and she copies it without its end.
    let text = text.strip_suffix('…').unwrap_or(text);
    let open = text.chars().next().filter(|c| quote(*c));
    let close = text.chars().last().filter(|_| open.is_none_or(|c| text.matches(c).count() > 1)).or(open);
    Some(if to.is_empty() || to.starts_with('-') || text.is_empty() || open.is_some() && open != close {
        Err("not sent: write it as fleet dm AGENT 'TEXT', one agent in each call of run, and nothing behind it.".to_owned())
    } else {
        Ok((to.to_owned(), text.trim_matches(quote).to_owned()))
    })
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

/// Puts the parts of the calls together: a stream gives the name once and the arguments in pieces, by the call's number.
/// -> true once she has written enough: more than are run at once, or one again that stands there already. She wrote the same
/// command nineteen times in a row, and he waited eight seconds for the end of that.
fn gather(calls: &mut Vec<Call>, parts: &Value) -> bool {
    for (n, part) in parts.as_array().into_iter().flatten().enumerate() {
        let at = part["index"].as_u64().map_or(n, |at| at as usize);
        if at >= AT_ONCE {
            return true;
        }
        while calls.len() <= at {
            calls.push(Call { id: format!("run{}", calls.len()), ..Call::default() });
        }
        let call = &mut calls[at];
        if let Some(id) = part["id"].as_str().filter(|id| !id.is_empty()) {
            call.id = id.to_owned();
        }
        call.name.push_str(part.pointer("/function/name").and_then(Value::as_str).unwrap_or_default());
        call.arguments.push_str(part.pointer("/function/arguments").and_then(Value::as_str).unwrap_or_default());
    }
    // The last one may still be written.
    let again = (1..calls.len().saturating_sub(1)).find(|n| calls[..*n].iter().any(|call| call.arguments == calls[*n].arguments));
    calls.truncate(again.unwrap_or(calls.len()));
    again.is_some()
}

/// A command that reads, which she wrote out as words instead of calling it: three times over in one turn, and he heard that
/// she had lost her words.
fn written_out(text: &str) -> Option<Call> {
    text.char_indices().filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric())).find_map(|(at, _)| {
        let line = text[at..].split(['"', '\n', '}', '<', '`', '\\']).next()?.trim();
        (["fleet ", "fab ", "cv "].iter().any(|program| line.starts_with(program)) && plan(line).is_ok())
            .then(|| Call { id: "run0".to_owned(), name: "run".to_owned(), arguments: json!({"command": line}).to_string() })
    })
}

/// The numbers in `text`, without the commas of thousands. A time gives two.
fn numbers(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let digit = |at: usize| chars.get(at).is_some_and(char::is_ascii_digit);
    let (mut out, mut now) = (HashSet::new(), String::new());
    for (at, c) in chars.iter().enumerate() {
        if c.is_ascii_digit() || *c == '.' && !now.is_empty() && digit(at + 1) {
            now.push(*c);
        } else if !(*c == ',' && !now.is_empty() && (1..=3).all(|n| digit(at + n)) && !digit(at + 4)) && !now.is_empty() {
            out.insert(std::mem::take(&mut now));
        }
    }
    out.insert(now);
    out.remove("");
    out
}

/// Every time in `text` with its minute of the day, "6 AM", "9:35 p.m." and "17:35"; false: a "5:35" that may be of either half.
fn times(text: &str) -> Vec<(String, u32, bool)> {
    static TIME: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(time) = TIME.get_or_init(|| python(r"(?i)(?:^|[^\d:.])(\d{1,2})(?::(\d\d))?(?::\d\d)?(?:\s?([ap])\.?m)?\b").ok()) else { return Vec::new() };
    let one = |found: Captures| {
        let (hour, minute) = (found[1].parse::<u32>().ok()?, found.get(2).and_then(|m| m.as_str().parse::<u32>().ok()));
        if minute.is_some_and(|m| m >= 60) {
            return None;
        }
        let at = match found.get(3).map(|half| half.as_str().eq_ignore_ascii_case("p")) {
            Some(late) if (1..=12).contains(&hour) => hour % 12 * 60 + if late { 720 } else { 0 },
            None if hour < 24 => hour * 60 + minute.map(|_| 0)?,
            _ => return None,
        };
        Some((found[0].trim_start_matches(|c: char| !c.is_ascii_digit()).to_owned(), at + minute.unwrap_or(0), found.get(3).is_some() || !(1..=12).contains(&hour)))
    };
    time.captures_iter(text).filter_map(one).collect()
}

/// What she has read or heard of numbers and times.
#[derive(Default)]
struct Known {
    numbers: HashSet<String>,
    minutes: HashSet<u32>,
}

impl Known {
    fn read(&mut self, text: &str) {
        self.numbers.extend(numbers(text));
        for (_, minute, sure) in times(text) {
            self.minutes.insert(minute);
            if !sure {
                self.minutes.insert((minute + 720) % 1440);
            }
        }
    }
}

/// A number or a time in `sentence` that stands in nothing she has read or heard. Up to twelve she may have counted herself, and
/// a full hour may stand for a time near it.
fn from_nowhere(sentence: &str, known: &Known) -> Option<String> {
    let near = |at: u32, known: &u32| {
        let d = at.abs_diff(*known);
        d < 1440 && d.min(1440u32.saturating_sub(d)) <= if at % 60 == 0 { 30 } else { 0 }
    };
    let time = times(sentence).into_iter().find(|(_, at, sure)| *sure && !known.minutes.iter().any(|minute| near(*at, minute)));
    time.map(|(said, ..)| said).or_else(|| numbers(sentence).into_iter().find(|n| !known.numbers.contains(n) && n.parse::<f64>().is_ok_and(|v| v > 12.0 || v.fract() != 0.0)))
}

/// What a name in her list is looked up with, by that name written as one word: a project and its lead by the lead's own sentence, any
/// other agent by what stood last in its rows. What is only a part of other names is none.
#[derive(Default)]
struct Listed(HashMap<String, String>);

impl Listed {
    fn of(led: &[String], lookups: &VoiceLookups) -> Self {
        let mut all = HashMap::new();
        for one in led {
            let (project, lead) = one.split_once(": ").unwrap_or((one, ""));
            for name in [project, &spoken_project_name(project), lead] {
                all.entry(compact_alnum(name)).or_insert_with(|| format!("fleet projects say {project}"));
            }
        }
        for agent in up(lookups) {
            all.entry(compact_alnum(&agent)).or_insert_with(|| format!("fleet chat search the --seat {agent} --since 3h"));
        }
        all.retain(|name, look| !matches!(name.as_str(), "" | "fleet") && !NAME_PARTS.contains(&name.as_str()) && plan(look).is_ok());
        Self(all)
    }

    /// The looks of all that `text` names, each once: "Kiln Yard" and "kiln-yard's" are one name, and "kiln codex" is not the kiln.
    fn named_in(&self, text: &str) -> Vec<&str> {
        let words: Vec<String> = text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase).collect();
        let (mut out, mut at): (Vec<&str>, usize) = (Vec::new(), 0);
        while at < words.len() {
            let longest = (1..=NAME_WORDS.min(words.len() - at)).rev().find_map(|n| Some((n, self.0.get(&words[at..at + n].concat())?)));
            out.extend(longest.map(|(_, look)| look.as_str()).filter(|look| !out.contains(look)));
            at += longest.map_or(1, |(n, _)| n);
        }
        out
    }

    /// What has to be looked up before `sentence` may be told: he or, when he names nobody, she names somebody of whom `seen` holds nothing.
    fn unseen(&self, his: &str, sentence: &str, seen: &HashSet<String>) -> Vec<String> {
        let of = |text| self.named_in(text).into_iter().filter(|look| !seen.contains(*look)).map(str::to_owned).collect::<Vec<_>>();
        let looks = Some(of(his)).filter(|looks| !looks.is_empty()).unwrap_or_else(|| of(sentence));
        if looks.len() > SAME_COMMANDS { vec!["fleet projects say".to_owned()] } else { looks }
    }
}

/// Why `sentence` is held back from speech, if it names a number or time she never read or claims something went out when nothing did.
fn hold_reason(sentence: &str, known: &Known, nothing_went: bool, asked_in_call: bool) -> Option<String> {
    if nothing_went && not_sent(sentence, asked_in_call) {
        return Some(NOTHING_WENT.to_owned());
    }
    from_nowhere(sentence, known).map(|number| format!("the sentence with {number} and what came after it were not read out, because that number stands in nothing you have read. Look it up, or say it without the number."))
}

/// The day on his clock. It stands behind the page and not beside his words: there she made up news in 40 of 72 first answers, here
/// in none (1-1).
fn today() -> String {
    let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| Zone::utc());
    format!("Today is {}.", crate::look::day_and_year(&zone, fleetd_infra::time::now_epoch()))
}

fn tools() -> Value {
    json!([{"type": "function", "function": {
        "name": "run",
        "description": "Runs one fleet, fab or cv command that reads, and gives back what it prints.",
        "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
    }}])
}

/// All agents that are up, from the read the console holds.
fn up(lookups: &VoiceLookups) -> Vec<String> {
    let seen = lookups.agents.as_ref().and_then(|read| read()).map(|(seen, _)| seen).unwrap_or_default();
    let mut agents: Vec<String> = seen.into_iter().filter(|a| a.word != "Down" && a.word != "Archived").map(|a| a.seat).collect();
    agents.sort_unstable();
    agents
}

/// Every name a command takes: the projects, each with its lead, and all agents that are up.
pub(super) fn names(led: &[String], lookups: &VoiceLookups) -> String {
    let agents = up(lookups);
    let agents = if agents.is_empty() { String::new() } else { format!("\nThe agents: {}.", agents.join(", ")) };
    format!("The projects, each with the agent that leads it: {}.{agents}", led.join(", "))
}

/// The talk so far behind the page, with the commands she ran for each turn of his and the start of what they
/// printed; what he did not hear of her answers is marked in it. Of all that has two turns of his behind it only
/// the beginning is kept. An answer that stands again further down is left out where it stood first: the model
/// writes at temperature 0, and what it reads twice it says a third time, to whatever he says.
pub(super) fn messages(cfg: &FrontConfig, names: &str, call: &CallSheetStore, ask_id: Option<&str>) -> Vec<Value> {
    let talk = call.recent_turns(ask_id);
    let whole = talk.iter().enumerate().rev().filter(|(_, (turn, _))| turn.role == "user").nth(1).map_or(0, |(at, _)| at);
    let short = |text: &str, most: usize| if text.chars().count() > most { format!("{} [and so on]", clip_chars(text, most)) } else { text.to_owned() };
    // The page says who he is; his name is the estate's setting.
    let page = call.rules().trim_end().replace(HIS_NAME, &if cfg.his_names.is_empty() { "the owner".to_owned() } else { cfg.his_names.join(" or ") });
    let mut out = vec![json!({"role": "system", "content": format!("{page}\n{names}\n{}{}", today(), cfg.tone.rules())})];
    // What he heard of her last answer is said beside his next words, and its text stands as she wrote it.
    let last = talk.iter().rposition(|(turn, _)| turn.role == "user").map_or(0, |at| at + 1);
    let mut below = HashSet::new();
    let mut again: Vec<bool> = talk.iter().rev().map(|(turn, text)| turn.role != "user" && word_count(text) >= 4 && !below.insert(normalize_sentence(text))).collect();
    again.reverse();
    let written = |at: usize, turn: &'_ CallTurn, text: &'_ str| -> String { if at >= last { turn.text.clone() } else { text.to_owned() } };
    let mut rows = talk.iter().enumerate().peekable();
    while let Some((at, (turn, text))) = rows.next() {
        let (his, old) = (turn.role == "user", at < whole);
        if his {
            out.push(json!({"role": "user", "content": text}));
        }
        // Each sentence of hers is a row of its own. The model reads her answer as the one it is: given in pieces, it learns to end
        // after one sentence.
        let mut hers = if his { Vec::new() } else { vec![(at, written(at, turn, text))] };
        while let Some((at, (turn, text))) = rows.next_if(|(_, (turn, _))| turn.role != "user") {
            hers.push((at, written(at, turn, text)));
        }
        // One sentence of its own is left: "The lead has it." of two orders is true of both.
        let twice = hers.iter().filter(|(at, _)| again[*at]).count();
        let mut hers: Vec<&str> = hers.iter().filter(|(at, _)| hers.len() == 1 || twice * 2 <= hers.len() && !again[*at]).map(|(_, text)| text.as_str()).collect();
        let runs = if his { call.runs_of(&turn.row_id) } else { &[] };
        if !runs.is_empty() {
            let id = |n: usize| format!("{}-{n}", turn.row_id);
            let calls = runs.iter().enumerate().map(|(n, (line, _))| json!({"id": id(n), "type": "function", "function": {"name": "run", "arguments": json!({"command": line}).to_string()}}));
            let (looks, answer): (Vec<&str>, Vec<&str>) = hers.into_iter().partition(|said| only_says_she_looks(said));
            hers = answer;
            out.push(json!({"role": "assistant", "content": looks.join(" "), "tool_calls": calls.collect::<Vec<_>>()}));
            out.extend(runs.iter().enumerate().map(|(n, (_, got))| json!({"role": "tool", "tool_call_id": id(n), "content": short(got, if old { OLDER_KEPT_CHARS } else { KEPT_CHARS })})));
        }
        if !hers.is_empty() {
            let hers = hers.join(" ");
            out.push(json!({"role": "assistant", "content": if old { short(&hers, OLDER_CHARS) } else { hers }}));
        }
    }
    out
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

const HEARD_WHOLE: &str = "he heard your last answer to its end";

/// What she reads before his words: of her last answer, what he heard and what not. Asked to go on she then tells
/// the rest, or that there is none; without it she told the old answer once more or began another look.
fn of_last_answer(call: &CallSheetStore, ask_id: &str) -> String {
    let talk = call.recent_turns(Some(ask_id));
    let from = talk.iter().rposition(|(turn, _)| turn.role == "user").map_or(0, |at| at + 1);
    let hers: Vec<&CallTurn> = talk[from..].iter().map(|(turn, _)| *turn).filter(|turn| !only_says_she_looks(&turn.text)).collect();
    if hers.is_empty() {
        return if from == 0 { String::new() } else { "he spoke on before you had answered the words above".to_owned() };
    }
    let Some(cut) = hers.iter().position(|turn| turn.heard == HeardState::Unheard) else { return format!("{HEARD_WHOLE}: if he says go on, say that this was all and run nothing; the rest of them after one of several means the others") };
    if hers[cut].cut.is_none() && !hers[cut].hung_up {
        return "he spoke before your last answer was at its end".to_owned();
    }
    let heard: Vec<&str> = hers[..cut].iter().map(|turn| turn.text.as_str()).chain(hers[cut].cut.as_ref().map(|cut| cut.heard.as_str())).filter(|part| !part.is_empty()).collect();
    let (whole, heard) = (hers.iter().map(|turn| turn.text.as_str()).collect::<Vec<_>>().join(" "), heard.join(" "));
    match whole.strip_prefix(heard.as_str()) {
        Some(rest) if !heard.is_empty() => format!("of your last answer he heard only up to {heard:?}; not heard: {:?}", rest.trim()),
        _ => format!("he heard nothing of your last answer: {whole:?}"),
    }
}

/// What a turn asks; a warm-up sends the same with one token to write, so that the server has the page and the talk read.
pub(super) fn body(cfg: &FrontConfig, messages: &[Value], warm: bool) -> Value {
    let mut body = chat_body(&cfg.model, if warm { 1 } else { MAX_TOKENS }, messages.to_vec());
    body["stream"] = json!(!warm);
    body["id_slot"] = json!(0);
    body["tools"] = tools();
    body
}

/// What the program tells the model, beside his words.
fn note(text: &str) -> Value {
    json!({"role": "user", "content": format!("[from the program, not from him: {text}]")})
}

/// All the model is given for his words, his own last. `went`: that his wish went out already.
fn opening(turn: &Turn, names: &str, went: &str) -> Vec<Value> {
    let &Turn { cfg, rt, his, words, started, .. } = turn;
    let (mut messages, last_answer) = {
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        let goes_on = call.before_he_speaks();
        let mut messages = messages(cfg, names, &call, Some(&his.ask_id));
        messages.truncate(if goes_on { usize::MAX } else { 1 });
        (messages, if goes_on { of_last_answer(&call, &his.ask_id) } else { String::new() })
    };
    // By microphone a sentence that begins small is the rest of the one before.
    // Not behind an answer he heard whole: the ear writes "and the rest of them." small, and she told him the same project again.
    let rest = if his.heard.is_some() && words.starts_with(char::is_lowercase) && !last_answer.starts_with(HEARD_WHOLE) { "; these words are the rest of the sentence he had begun before" } else { "" };
    let half = if words.ends_with(BROKE_OFF) { "; his sentence broke off and he has been silent since: ask him in a few words for the rest of it, and nothing goes out yet" } else { "" };
    let went = if went.is_empty() { super::outgoing::went_meanwhile(turn).unwrap_or_default() } else { went.to_owned() };
    let said_ms = super::call_record::now_epoch_ms() - started.elapsed().as_millis() as u64;
    let now = crate::outward::pacific(said_ms as f64 / 1000.0);
    if cfg.card_yes && rt.lookups.cards.is_some() {
        messages.push(note("Of his cards, `fleet decide show ID` reads one whole: its title, what it asks, the choices, and the one change a plain yes would set. Tell him that in your words. When his next whole sentence is only a yes, the program sets it and tells him; a card that is his to press alone is never set by a yes. You set nothing yourself."));
    }
    // In one bracket with his words it made her answer "How is the kiln doing?" out of her head: 28 of 72, and none since it stands alone (1-1).
    if !last_answer.is_empty() {
        messages.push(note(&last_answer));
    }
    messages.push(json!({"role": "user", "content": format!("[it is {now}; you hear him{rest}{half}{went}] {words}")}));
    messages
}

/// What a command that reads printed, whether it did, and what belongs to it: that it was searched, and the program's word on it.
type Look = (bool, String, bool, Option<String>);

/// The commands that read of an ask ahead of his turn, by their line: each has its output as soon as it is there.
type Looks = Arc<Mutex<HashMap<String, Arc<OnceLock<Look>>>>>;

/// The first ask of a turn, sent before it is known whether his words are whole and what the code does with them. Nothing of it is
/// spoken or sent until the turn takes it, and only what reads runs before; one that is not taken is given up, and the model stops
/// writing.
pub(super) struct FirstAsk {
    got: mpsc::Receiver<Ahead>,
    looks: Looks,
    stop: Arc<AtomicBool>,
    /// Begun at the page's "try", and whether a turn took it.
    tried: Option<Arc<Tries>>,
    used: AtomicBool,
    /// All it wrote to run only reads.
    reads: Arc<AtomicBool>,
    /// His words went on ahead of their wait, which began then: a letter of this turn waits it out first.
    pub(super) owes: Option<Instant>,
}

/// Of the asks begun at a try, since the server began: begun, taken by a turn, given up.
pub(super) type Tries = [AtomicUsize; 3];

/// How long such an ask waits for its turn.
const TRY_HOLDS: Duration = Duration::from_secs(3);

/// The asks begun while he may still go on, one for a call: its try's number, its words, and the ask.
#[derive(Default)]
pub(super) struct Early {
    held: Mutex<HashMap<CallKey, (u64, String, Option<FirstAsk>)>>,
    pub(super) tries: Arc<Tries>,
}

impl Early {
    /// Try number `no` of this call with these words; `ask` makes none of words that no model is asked for. The one before it
    /// is given up.
    pub(super) fn hold(self: &Arc<Self>, call: &CallKey, no: u64, words: &str, ask: impl FnOnce() -> Option<FirstAsk>) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.get(call).is_some_and(|(newest, ..)| *newest >= no) {
            return;
        }
        held.remove(call);
        let ask = ask().map(|mut ask| {
            self.tries[0].fetch_add(1, Ordering::SeqCst);
            ask.tried = Some(Arc::clone(&self.tries));
            ask
        });
        held.insert(call.clone(), (no, words.to_owned(), ask));
        let (early, call) = (Arc::clone(self), call.clone());
        let late = move || {
            std::thread::sleep(TRY_HOLDS);
            early.give_up(|of, newest| *of == call && newest == no);
        };
        if std::thread::Builder::new().name("voice-try-ends".into()).spawn(late).is_err() {
            held.clear();
        }
    }

    pub(super) fn give_up(&self, gone: impl Fn(&CallKey, u64) -> bool) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).retain(|of, (no, ..)| !gone(of, *no));
    }

    /// The ask of this call, if it asked with just these words; of other words it is given up.
    fn take(&self, call: &CallKey, words: &str) -> Option<FirstAsk> {
        let (_, asked, ask) = self.held.lock().unwrap_or_else(|e| e.into_inner()).remove(call)?;
        ask.filter(|_| asked == words)
    }
}

enum Ahead {
    Asks(Value),
    Words(String),
    Calls(Value),
    Ends(Result<(), String>),
}

impl Drop for FirstAsk {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tries) = &self.tried {
            tries[if self.used.load(Ordering::SeqCst) { 1 } else { 2 }].fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl FirstAsk {
    /// The one a try of this call began with just these words, else a new one.
    pub(super) fn of(turn: &Turn) -> Self {
        turn.rt.early.take(&turn.his.call, turn.words).unwrap_or_else(|| Self::begin(turn))
    }

    pub(super) fn begin(turn: &Turn) -> Self {
        let (tell, got) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (store, cfg, rt, his, words, started) = (turn.store.clone(), turn.cfg.clone(), turn.rt.clone(), turn.his.clone(), turn.words.to_owned(), turn.started);
        let (given_up, seq) = (Arc::clone(&stop), turn.rt.turn_seq.load(Ordering::SeqCst) + 1);
        let looks = Looks::default();
        let begun = Arc::clone(&looks);
        let reads = Arc::new(AtomicBool::new(false));
        let only = Arc::clone(&reads);
        let asks = move || {
            let turn = Turn { store: &store, owner_name: "", cfg: &cfg, rt: &rt, his: &his, words: &words, started };
            let names = names(&rt.names.get(&store, &cfg.lead), &rt.lookups);
            let body = body(&cfg, &opening(&turn, &names, ""), false);
            let _ = tell.send(Ahead::Asks(body.clone()));
            let wanted = || !given_up.load(Ordering::SeqCst) && !rt.closing.load(Ordering::SeqCst);
            let limit = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
            let Some(_permit) = rt.gate.acquire(LlmPriority::OwnerTurn(seq), limit).filter(|_| wanted()) else { return };
            let (endpoint, headers) = llm_request_target(&cfg);
            let mut calls = Vec::new();
            let ends = stream_chat(&rt.gate, &endpoint, &body, &headers, limit, WRITES_FOR, wanted, |piece| {
                let _ = tell.send(match piece {
                    Piece::Words(words) => Ahead::Words(words.to_owned()),
                    Piece::Calls(parts) => {
                        gather(&mut calls, parts);
                        Ahead::Calls(parts.clone())
                    }
                });
                true
            });
            // He may still go on: only what reads runs now. A letter is no such command, and a card waits for the turn that reads it to him.
            for line in calls.iter().filter(|call| ends.is_ok() && wanted() && call.name == "run").filter_map(command_line) {
                let Some(planned) = plan(&line).ok().filter(|planned| decide_show(&planned.argv).is_none()) else { continue };
                let prints = Arc::new(OnceLock::new());
                let (at, store, cfg, lookups, folder) = (Arc::clone(&prints), store.clone(), cfg.clone(), rt.lookups.clone(), OnceLock::new());
                let named = line.clone();
                let looks = move || drop(at.set(look(Ok(planned), &named, &cfg, &store, &lookups, &folder)));
                if std::thread::Builder::new().name("voice-run".into()).spawn(move || fleetd_infra::dutyio::fold("voice-front", looks)).is_ok() {
                    begun.lock().unwrap_or_else(|e| e.into_inner()).insert(line, prints);
                }
            }
            let looks_up = |call: &Call| call.name == "run" && command_line(call).is_some_and(|line| plan(&line).is_ok());
            only.store(ends.is_ok() && !calls.is_empty() && calls.iter().all(looks_up), Ordering::SeqCst);
            let _ = tell.send(Ahead::Ends(ends));
        };
        let spawned = std::thread::Builder::new().name("voice-first-ask".into()).spawn(move || fleetd_infra::dutyio::fold("voice-front", asks));
        if let Err(e) = spawned {
            eprintln!("fleetd-console: voice-front does not ask ahead: {e}");
        }
        Self { got, looks, stop, tried: None, used: AtomicBool::new(false), reads, owes: None }
    }

    pub(super) fn only_reads(&self) -> bool {
        self.reads.load(Ordering::SeqCst)
    }

    /// Whether it asked just this, and the model had not failed by now.
    fn is(&self, body: &Value) -> Option<Option<Ahead>> {
        match self.got.recv().ok()? {
            Ahead::Asks(asked) if asked == *body => {}
            _ => return None,
        }
        let first = match self.got.try_recv() {
            Ok(Ahead::Ends(Err(_))) | Err(mpsc::TryRecvError::Disconnected) => return None,
            Ok(first) => Some(first),
            Err(mpsc::TryRecvError::Empty) => None,
        };
        self.used.store(true, Ordering::SeqCst);
        Some(first)
    }

    /// The same as [`stream_chat`], of what it wrote until now and writes from here on.
    fn read(&self, mut first: Option<Ahead>, wanted: impl Fn() -> bool, mut on_piece: impl FnMut(Piece<'_>) -> bool) -> Result<(), String> {
        loop {
            if !wanted() {
                return Err("nobody wants it any more".into());
            }
            let next = match first.take() {
                Some(next) => Ok(next),
                None => self.got.recv_timeout(Duration::from_millis(50)),
            };
            match next {
                Ok(Ahead::Words(words)) => drop(on_piece(Piece::Words(&words))),
                Ok(Ahead::Calls(calls)) => drop(on_piece(Piece::Calls(&calls))),
                Ok(Ahead::Ends(ends)) => return ends,
                Ok(Ahead::Asks(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("voice line busy".into()),
            }
        }
    }
}

/// One turn of his. Every sentence is a row as soon as it is whole; the commands run once she has written them. When he speaks over
/// it or says something new, the stream, the commands and all that was still to be said are dropped, but not an order of his.
/// -> false when the words were not for her: nothing was said or run.
pub(super) fn answer(turn: &Turn, giving: &Giving, my_seq: u64, near: Option<SaidNear>, ahead: Option<FirstAsk>) -> bool {
    let mut given = Vec::new();
    let for_her = talk(turn, giving, my_seq, near, ahead, &mut given);
    // Their answers are read behind what she says now.
    for Given { to, question } in given {
        watch(turn.store, turn.cfg, turn.rt, turn.owner_name, &to.room, question, None);
    }
    for_her
}

fn talk(turn: &Turn, giving: &Giving, my_seq: u64, mut near: Option<SaidNear>, mut ahead: Option<FirstAsk>, given: &mut Vec<Given>) -> bool {
    let &Turn { store, cfg, rt, his, words, started, .. } = turn;
    let sheet = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let led = rt.names.get(store, &cfg.lead);
    let (names, listed) = (names(&led, &rt.lookups), Listed::of(&led, &rt.lookups));
    let (said_before, ran_before, sent_before) = {
        let call = sheet();
        // What he did not hear of it may be said again.
        let heard = call.recent_turns(Some(&his.ask_id)).into_iter().filter(|(turn, _)| turn.role != "user" && turn.heard != HeardState::Unheard);
        let said: HashSet<String> = heard.map(|(turn, _)| normalize_sentence(&turn.text)).collect();
        let sent: Vec<String> = call.runs().flatten().filter(|(_, got)| got.starts_with("sent: ")).map(|(line, _)| line.clone()).collect();
        let ran: Vec<Vec<String>> = call.runs().map(|runs| runs.iter().map(|(line, _)| line.clone()).collect()).collect();
        (said, ran, sent)
    };
    let went = giving.went_already().map(|went| format!("; he means his wish of a moment ago. {went} Tell him so in one sentence")).unwrap_or_default();
    let mut messages = opening(turn, &names, &went);
    // A command in the talk counts too: "in the last 24 hours" stands in what she asked.
    let mut known = Known::default();
    known.read(&today());
    messages.iter().skip(1).for_each(|m| known.read(&format!("{} {}", m["content"].as_str().unwrap_or_default(), m["tool_calls"])));
    // Of whom something was printed or told in this call: his own words show nothing of them.
    let shown = messages.iter().skip(1).filter(|m| m["role"] != "user").filter_map(|m| m["content"].as_str());
    let mut seen: HashSet<String> = shown.flat_map(|text| listed.named_in(text)).map(str::to_owned).collect();
    let mut looked_for_her = false;
    let dropped = || rt.closing.load(Ordering::SeqCst) || rt.turn_seq.load(Ordering::SeqCst) != my_seq || sheet().is_cut_in(&his.ask_id);
    let first_timeout = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
    let (mut row1_ms, mut spoken, mut ran) = (None, Vec::<String>::new(), Vec::<Ran>::new());
    let (mut why, mut again, mut tries, mut round, mut called, folder) = ("one loop", 0, None, 0, None, Arc::new(OnceLock::new()));
    // What she wrote and nobody heard, each with its reason: the turn's line in the ledger has it.
    let mut kept_back: Vec<String> = Vec::new();
    let mut told_last = false;
    let (mut wrote, mut no_way, mut told_to_send, asked_in_call) = (false, None, false, sheet().has_asked());
    let owes = ahead.as_ref().and_then(|ahead| ahead.owes);
    let may_send = || owes.is_none_or(|since| waits_out(rt, &his.call, since, dropped));
    // He orders it, and she asks him nothing.
    let for_the_code = |spoken: &[String]| giving.must() && !spoken.last().is_some_and(|said| said.ends_with('?')) && !rt.closing.load(Ordering::SeqCst);
    loop {
        let last_round = round == ROUNDS || tries == Some(0);
        if last_round && !std::mem::replace(&mut told_last, true) {
            messages.push(json!({"role": "user", "content": "[from the program, not from him: no more commands in this turn. Tell him now what you found, or what you could not see.]"}));
        }
        let mut body = body(cfg, &messages, false);
        if last_round {
            body["tool_choice"] = json!("none");
        }
        let nothing_went = !wrote;
        // What went out earlier in the call she may tell as done, but not when he orders it now or a letter of this turn failed.
        let asked_in_call = asked_in_call && !giving.must() && !ran.iter().any(|got| !got.sent && letter(&got.what).is_some());
        let (mut text, mut calls, mut last, from) = (String::new(), Vec::new(), String::new(), spoken.len());
        // The beginning of an answer that is one of hers from before, word for word: it waits for what comes behind it.
        let mut old = String::new();
        // Why a sentence, and all behind it, was not read out: the model is told, and asked once more.
        let mut held: Option<String> = None;
        // Another "let me ..." of this turn: nobody hears it when a command follows it.
        let mut waits: Option<String> = None;
        // What the program looks up, for she began to tell of somebody without a look.
        let looks_first = RefCell::new(Vec::new());
        let by_heart = !ran.iter().any(|got| got.ok && !got.sent);
        let may_look = by_heart && !last_round && !looked_for_her && nothing_went && !giving.must();
        let (mut not_for_her, mut writes, mut whole) = (false, Sentences::default(), Vec::new());
        let (enough, silent) = (Cell::new(false), Cell::new(spoken.is_empty()));
        let has: Vec<(String, String)> = given.iter().map(|one| (one.to.seat.clone(), one.to.label.clone())).collect();
        let say_checked = |sentence: &str, held: &mut Option<String>, kept_back: &mut Vec<String>, spoken: &mut Vec<String>, row1_ms: &mut Option<u64>| {
            // Whose letter it is the code knows; what she says of another is not read out.
            let by_code = Some(sentence).filter(|said| !has.is_empty() && not_sent(said, false)).and_then(|said| giving.who_has_it(said, &has));
            kept_back.extend(by_code.iter().map(|_| format!("{sentence} [held: another has it]")));
            let sentence = by_code.as_deref().unwrap_or(sentence);
            *held = hold_reason(sentence, &known, nothing_went, asked_in_call);
            let tells = may_look && held.as_deref() != Some(NOTHING_WENT) && !only_says_she_looks(sentence) && !sentence.ends_with('?');
            let mut first = if tells { listed.unseen(words, sentence, &seen) } else { Vec::new() };
            // "Seven times eight is 56." stands in no record of his, nor does what she thinks of a name.
            let unproven = by_heart && held.as_deref() != Some(NOTHING_WENT) && (held.is_some() || !first.is_empty());
            if unproven && !tells_news(&rt.gate, words, sentence, cfg) {
                *held = None;
                first.clear();
            }
            if !first.is_empty() {
                kept_back.push(format!("{sentence} [held: told without a look]"));
                *held = Some(NO_COMMAND.to_owned());
                enough.set(true);
                looks_first.replace(first);
            } else if let Some(why) = held.as_deref() {
                kept_back.push(format!("{sentence} [held: {}]", clip_chars(why, 60)));
            }
            let new = unsaid_in(spoken, sentence);
            if held.is_none() && !new.trim().is_empty() {
                silent.set(false);
                his.said_to_her();
                say_front_spoken(store, cfg, his, rt, started, row1_ms, spoken, new.trim());
            }
        };
        let mut take = |whole: &mut Vec<String>, not_for_her: &mut bool, runs: bool| {
            if runs {
                waits = None;
            }
            for sentence in whole.drain(..) {
                *not_for_her = *not_for_her || row1_ms.is_none() && near.take().is_some_and(SaidNear::holds);
                if held.is_some() {
                    kept_back.push(sentence);
                    continue;
                }
                if *not_for_her || dropped() {
                    continue;
                }
                let looks = |said: &str| only_says_she_looks(said) || said.to_lowercase().starts_with("let me ");
                last = sentence.clone();
                let nothing_new = again == 0 && nothing_went && !looks(&sentence) && spoken.iter().all(|said| only_says_she_looks(said)) && said_before.contains(&normalize_sentence(&sentence));
                let sentence = if old.is_empty() { sentence } else { format!("{old} {sentence}") };
                if nothing_new {
                    let more = !old.is_empty();
                    old = sentence;
                    if more && word_count(&old) >= SAID_BEFORE_WORDS {
                        kept_back.push(format!("{old} [held: said before]"));
                        held = Some(say_no_old_answer(words, !ran.is_empty()));
                        enough.set(true);
                    }
                    continue;
                }
                old.clear();
                if looks(&sentence) && spoken.iter().any(|said: &String| looks(said)) {
                    waits = (!runs).then_some(sentence);
                    continue;
                }
                let sentence = waits.take().into_iter().chain([sentence]).collect::<Vec<_>>().join(" ");
                say_checked(&sentence, &mut held, &mut kept_back, &mut spoken, &mut row1_ms);
            }
        };
        let asked = ahead.take().and_then(|ahead| ahead.is(&body).map(|first| (ahead, first)));
        let begun = asked.as_ref().map(|(ahead, _)| Arc::clone(&ahead.looks)).unwrap_or_default();
        let wanted = || !dropped() && !enough.get();
        let on_piece = |piece: Piece<'_>| match piece {
            Piece::Words(delta) => {
                text.push_str(delta);
                writes.push(delta, &mut whole);
                let stands = !whole.is_empty();
                take(&mut whole, &mut not_for_her, false);
                stands
            }
            Piece::Calls(parts) => {
                // Her words before a command end with it.
                if calls.is_empty() {
                    called.get_or_insert_with(Instant::now);
                    writes.finish(&mut whole);
                    take(&mut whole, &mut not_for_her, true);
                }
                if !enough.get() {
                    enough.set(gather(&mut calls, parts));
                }
                // Six commands take her a second and more to write.
                if silent.get() && called.is_some_and(|at: Instant| at.elapsed() >= LOOKS_FOR) && calls.iter().any(|call| !call.arguments.contains("fleet dm")) {
                    whole.push(LET_ME_LOOK.to_owned());
                    take(&mut whole, &mut not_for_her, false);
                }
                true
            }
        };
        let outcome = if let Some((ahead, first)) = asked {
            ahead.read(first, wanted, on_piece)
        } else if let Some(_permit) = rt.gate.acquire(LlmPriority::OwnerTurn(my_seq), first_timeout) {
            let (endpoint, headers) = llm_request_target(cfg);
            stream_chat(&rt.gate, &endpoint, &body, &headers, first_timeout, WRITES_FOR, wanted, on_piece)
        } else {
            Err("voice line busy".into())
        };
        let outcome = if enough.get() { Ok(()) } else { outcome };
        if outcome.is_ok() {
            writes.finish(&mut whole);
        }
        take(&mut whole, &mut not_for_her, false);
        // Nothing runs before it is known that he spoke to her.
        if not_for_her || row1_ms.is_none() && near.take().is_some_and(SaidNear::holds) {
            return false;
        }
        if writes.broken {
            kept_back.push(format!("[no speech: {}]", clip_chars(&text, 300)));
        }
        if dropped() {
            why = "one loop: he spoke";
            break;
        }
        if let Err(e) = outcome {
            if spoken.is_empty() && ran.is_empty() && may_send() {
                giving.without_the_model(&e);
                return true;
            }
            why = "one loop: the model broke off";
            // What the code still gives on, below, he hears there, once it has gone.
            if wrote || no_way.is_some() || !for_the_code(&spoken) {
                his.said_to_her();
                // What an agent had before this turn is not sent now.
                let had = || ran.iter().find(|got| got.sent).map(|got| got.text.clone()).or_else(|| giving.went_already());
                let line = if given.is_empty() { had().unwrap_or_else(|| PLAIN_FAILURE_LINE.to_owned()) } else { SENT_AND_LOST.to_owned() };
                say_front_spoken(store, cfg, his, rt, started, &mut row1_ms, &mut spoken, &line);
            }
            break;
        }
        if held.is_none() && !old.is_empty() {
            if calls.is_empty() && word_count(&old) >= SAID_BEFORE_WORDS {
                kept_back.push(format!("{old} [held: said before]"));
                held = Some(say_no_old_answer(words, !ran.is_empty()));
            } else {
                say_checked(&old, &mut held, &mut kept_back, &mut spoken, &mut row1_ms);
            }
        }
        let looks_first = looks_first.take();
        if !looks_first.is_empty() {
            (held, looked_for_her) = (None, true);
            text.clear();
            calls = looks_first.iter().enumerate().map(|(n, line)| Call { id: format!("look{n}"), name: "run".to_owned(), arguments: json!({"command": line}).to_string() }).collect();
        }
        let mut lines = HashSet::new();
        calls.retain(|call| !last_round && !call.name.is_empty() && lines.insert(call.arguments.clone()));
        if calls.is_empty() && writes.broken && !last_round && ran.is_empty() {
            if let Some(call) = written_out(&text) {
                calls.push(call);
                text.clear();
            }
        }
        if calls.is_empty() {
            // She said that she looks and called nothing, or wrote the call as words.
            let promised = writes.broken || if ran.is_empty() { promises_lookup_or_check(&text) } else { only_says_she_looks(&last) };
            held = held.or_else(|| promised.then(|| NO_COMMAND.to_owned()));
            if let Some(waits) = waits.filter(|_| held.is_none()) {
                say_checked(&waits, &mut held, &mut kept_back, &mut spoken, &mut row1_ms);
            }
            held = held.or_else(|| spoken.iter().all(|said| only_says_she_looks(said)).then(|| NO_ANSWER.to_owned()));
            let must = giving.must() && !wrote && no_way.is_none() && !last.trim_end().ends_with('?');
            held = held.or_else(|| (must && !std::mem::replace(&mut told_to_send, true)).then(|| NOT_GIVEN_ON.to_owned()));
        }
        calls.truncate(tries.unwrap_or(AT_ONCE));
        // A list of commands copies itself like an answer does.
        let same = |runs: &Vec<String>| calls.iter().all(|call| command_line(call).is_some_and(|line| runs.contains(&clip_chars(&line, 160))));
        if again == 0 && ran.is_empty() && calls.len() >= SAME_COMMANDS && ran_before.iter().any(same) {
            kept_back.push("[the commands of another turn, not run]".to_owned());
            held = Some(format!("you ran exactly these for other words of his, and what they printed stands above, so they were not run. His words now: {words:?}. Answer them, or run what they need; if that is the same again, run it again."));
            calls.clear();
        }
        if calls.is_empty() && (held.is_none() || again == ASKED_AGAIN) {
            break;
        }
        if calls.is_empty() {
            again += 1;
            messages.push(json!({"role": "assistant", "content": text}));
        } else {
            let asked: Vec<Value> = calls.iter().map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}})).collect();
            round += 1;
            let silent = spoken.is_empty();
            let slow = || {
                if silent && !dropped() {
                    his.said_to_her();
                    say_front_spoken(store, cfg, his, rt, started, &mut row1_ms, &mut spoken, LET_ME_LOOK);
                }
            };
            // Letters go at once and in her order; the rest runs side by side.
            let mut letters: Vec<_> = calls.iter().map(|call| command_line(call).filter(|_| call.name == "run").and_then(|line| Some((letter(&line)?, line)))).collect();
            if letters.iter().any(Option::is_some) && !may_send() {
                why = "one loop: he spoke";
                break;
            }
            giving.one_for_each(&mut letters.iter_mut().flatten().filter_map(|(letter, _)| letter.as_mut().ok()).collect::<Vec<_>>(), given);
            let mut sent = Vec::new();
            for one in letters {
                sent.push(one.map(|(one, line)| {
                    let wrote_to = letter(&line).and_then(Result::ok).map(|(to, _)| to);
                    let (at, what) = (Instant::now(), clip_chars(&line, 160));
                    // She has the whole talk before her: what she sends again after it was held goes out.
                    let insists = ran.iter().any(|got| got.text.starts_with(HELD));
                    let read = one.and_then(|(to, hers)| match sent_before.contains(&what) && giving.went_already().is_none() && !insists && !giving.goes_on() && !giving.must() && of_card(&hers).is_empty() {
                        // A letter copies itself like an answer does. What he orders goes out all the same, and so do a second word on a card, the rest
                        // of a sentence and his yes to an offer: his words are sent, not hers.
                        true => Err(SENT_BEFORE.to_owned()),
                        false => giving.give(&to, &hers, insists, given),
                    });
                    let read = read.map(|text| text + &wrote_to.and_then(|to| giving.not_to(&to, given)).unwrap_or_default());
                    // One that did not go out leaves his order to the code, and she can not say that it did.
                    wrote |= read.is_ok();
                    no_way = no_way.take().or_else(|| read.as_ref().err().filter(|why| why.starts_with(NO_WAY)).cloned());
                    Ran { what, ms: at.elapsed().as_millis() as u64, ok: read.is_ok(), sent: read.is_ok(), text: read.unwrap_or_else(|why| why) }
                }));
            }
            held = held.filter(|held| !wrote || held != NOTHING_WENT);
            let got = run_all(&calls, sent, &ran, &begun, cfg, rt, store, &folder, called.unwrap_or(started), his.call.clone(), his.via == TurnSource::Phone, slow);
            let prompt = if cfg.card_yes && his.via == TurnSource::Phone { sheet().staged_card_prompt(&his.call) } else { None };
            if let Some(prompt) = prompt.filter(|_| !dropped()) {
                his.said_to_her();
                say_front_spoken(store, cfg, his, rt, started, &mut row1_ms, &mut spoken, &prompt);
            }
            // What the program said for her stands in the talk as hers.
            if text.trim().is_empty() && spoken.len() > from {
                text = spoken[from..].join(" ");
            }
            messages.push(json!({"role": "assistant", "content": text, "tool_calls": asked}));
            for (call, got) in calls.iter().zip(got) {
                known.read(&format!("{} {}", got.what, got.text));
                seen.extend(listed.named_in(&got.text).into_iter().map(str::to_owned));
                messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": got.text}));
                ran.push(got);
            }
            let answered = ran[ran.len() - calls.len()..].iter().any(|got| got.ok);
            tries = (!answered).then(|| tries.map_or(TRIES, |left: usize| left.saturating_sub(calls.len())));
        }
        if let Some(held) = held {
            messages.push(json!({"role": "user", "content": format!("[from the program, not from him: {held}]")}));
        }
        if dropped() {
            why = "one loop: he spoke";
            break;
        }
    }
    // His order goes out though he spoke on, or she would not send it, or not to each he named.
    let some_without = wrote && !giving.without_it(given).is_empty();
    let (mut lost, mut line) = (None, None);
    if let Some(no_way) = no_way.filter(|_| !wrote && for_the_code(&spoken)) {
        // She has read it, and tells him.
        lost = Some(format!(": {}", why_not(&no_way)));
    } else if giving.to_each() && some_without && for_the_code(&spoken) || !wrote && for_the_code(&spoken) {
        why = "one loop: given on by the code";
        let on = giving.give_on(given);
        lost = on.lost().map(|lost| format!(" {lost}"));
        line = on.line().filter(|_| !wrote || on.did_something());
    } else if some_without && !given.is_empty() {
        line = giving.nothing_to(given);
    }
    if let Some((name, nobody)) = giving.nobody_called().filter(|_| !given.is_empty()) {
        if !spoken.iter().any(|said| said.contains(&name)) {
            line = Some(line.map_or_else(|| nobody.clone(), |line| format!("{line} {nobody}")));
        }
    }
    if let Some(lost) = lost.filter(|_| dropped()) {
        // He spoke on: he hears it beside the answer to his next words.
        emit_returning_answer(store, cfg, rt, "", &format!("\"{}\" did not go out{lost}", clip_chars(words, 80)), &his.call);
    } else if let Some(line) = line.filter(|_| !dropped()) {
        his.said_to_her();
        say_front_spoken(store, cfg, his, rt, started, &mut row1_ms, &mut spoken, &line);
    }
    if !ran.is_empty() {
        let runs = ran.iter().map(|got| (got.what.clone(), clip_chars(&got.text, KEPT_CHARS))).collect();
        sheet().note_runs(&his.ask_id, runs);
    }
    if ran.iter().any(|one| one.ok && !one.sent) {
        sheet().mark_looked(&his.ask_id);
    }
    // Not a word, or none but that she looks.
    if spoken.iter().all(|said| only_says_she_looks(said)) && !dropped() {
        why = "one loop: nothing to say";
        his.said_to_her();
        let has_it = given.last().map(|one| format!("{} has it.", one.to.label));
        let line = match has_it.or_else(|| ran.iter().find(|got| got.sent).map(|got| got.text.clone())) {
            Some(line) => line,
            None if ran.is_empty() => PLAIN_FAILURE_LINE.to_owned(),
            None if ran.iter().all(|got| letter(&got.what).is_some()) => "I have sent nothing. Tell me once more what should go out, and to whom.".to_owned(),
            None => "I looked, and I have no good answer to that.".to_owned(),
        };
        say_front_spoken(store, cfg, his, rt, started, &mut row1_ms, &mut spoken, &line);
    }
    let ms = started.elapsed().as_millis() as u64;
    let (row, seat) = given.first().map_or((None, &cfg.seat), |one| (Some(one.question.row_id.as_str()), &one.to.seat));
    append_triage_ledger(store, &his.ask_id, row, words, seat, &[], Some(1.0), false, why, ms, row1_ms.unwrap_or(ms), &ran, &spoken.join(" "), &kept_back.join(" | "));
    true
}

/// An agent has answered what he asked (`about`), or writes to him unasked, and she tells him in her words. None: the model gave
/// none that can be told.
pub(super) fn tell_reply(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, who: &str, about: Option<&str>, reply: &str) -> Option<String> {
    let names = names(&rt.names.get(store, &cfg.lead), &rt.lookups);
    let mut messages = messages(cfg, &names, &rt.call.lock().unwrap_or_else(|e| e.into_inner()), None);
    // Unasked, a long message must not become a long speech: an answer he asked for is told whole.
    let (did, short) = about.map_or_else(|| ("writes to him, unasked".to_owned(), " Name who writes. At most three short sentences, what matters to him first."), |about| (format!("has answered him on \"{about}\""), ""));
    messages.push(note(&format!("{who} {did}. Tell him now what they say, as from them, and nothing else; run nothing.{short} Their words: {}", on_his_clock(reply))));
    let mut known = Known::default();
    messages.iter().skip(1).for_each(|m| known.read(m["content"].as_str().unwrap_or_default()));
    let mut body = body(cfg, &messages, false);
    body["tool_choice"] = json!("none");
    let limit = fleetd_infra::time::safe_duration_secs(cfg.timeout_s).max(Duration::from_secs(4));
    let _permit = rt.gate.acquire(LlmPriority::Reply, limit)?;
    let (endpoint, headers) = llm_request_target(cfg);
    let (mut words, mut said) = (Sentences::default(), Vec::new());
    let outcome = stream_chat(&rt.gate, &endpoint, &body, &headers, limit, WRITES_FOR, || !rt.closing.load(Ordering::SeqCst), |piece| {
        if let Piece::Words(delta) = piece {
            words.push(delta, &mut said);
        }
        !said.is_empty()
    });
    words.finish(&mut said);
    // Half an answer, a number of her own or a promise: he hears theirs instead.
    let good = outcome.is_ok() && !words.broken && !said.is_empty() && !said.iter().any(|one| from_nowhere(one, &known).is_some() || not_sent(one, true));
    good.then(|| said.join(" "))
}

/// Of an answer to earlier words of his: what the model is told. His words stand in it, for without them it takes the next old answer.
fn say_no_old_answer(words: &str, looked: bool) -> String {
    let from = if looked { ", from what the commands printed" } else { "" };
    format!("he has heard that from you before, so it was not read out. His words now: {words:?}. Answer them{from}. If he asks to hear the same again, say it again; if he wants the rest of it, there is none: tell him that in a few words.")
}

fn command_line(call: &Call) -> Option<String> {
    serde_json::from_str::<Value>(&call.arguments).ok()?["command"].as_str().map(str::to_owned)
}

fn decide_show(argv: &[String]) -> Option<String> {
    match argv {
        [f, d, s, id, rest @ ..] if f == "fleet" && d == "decide" && s == "show" && !id.starts_with('-') => {
            rest.iter().all(|w| w.starts_with('-')).then(|| id.clone())
        }
        _ => None,
    }
}

/// The commands of one round side by side, in their order; one that `ran` in this turn already is not run again. `slow` is called
/// once when they take longer than [`LOOKS_FOR`] from `since` on. What `got` holds already is not run, and what `begun` holds ahead of the turn is waited for. Of one still out after [`HOLDS_THE_OTHERS`] she reads just that.
#[allow(clippy::too_many_arguments)]
fn run_all(calls: &[Call], mut got: Vec<Option<Ran>>, ran: &[Ran], begun: &Looks, cfg: &FrontConfig, rt: &FrontRuntime, store: &ChatStore, at: &Arc<OnceLock<Option<PathBuf>>>, since: Instant, call_key: CallKey, phone: bool, slow: impl FnOnce()) -> Vec<Ran> {
    let room = (ROUND_CHARS / calls.len().max(1)).min(OUTPUT_CHARS);
    let result = |what: String, ms: u64, ok: bool, text: String| Ran { what, ms, ok, text, sent: false };
    let lines: Vec<String> = calls.iter().map(|call| command_line(call).unwrap_or_default()).collect();
    let (started, mut slow, (tell, told)) = (Instant::now(), Some(slow), mpsc::channel());
    for (n, (call, line)) in calls.iter().zip(&lines).enumerate() {
        if got[n].is_some() {
            continue;
        }
        let what = clip_chars(line, 160);
        if ran.iter().any(|got| got.what == what) {
            got[n] = Some(result(what, 0, false, "[this ran in this turn already, its output stands above: answer from it]".to_owned()));
            continue;
        }
        let planned = if call.name == "run" { plan(line) } else { Err(format!("not run: there is no tool {}.", call.name)) };
        let (tell, store, cfg, lookups, at, line) = (tell.clone(), store.clone(), cfg.clone(), rt.lookups.clone(), Arc::clone(at), line.clone());
        let (card_sheet, call_key) = (Arc::clone(&rt.call), call_key.clone());
        let ahead = begun.lock().unwrap_or_else(|e| e.into_inner()).remove(&line);
        // Not scoped: one that nobody waits for any more ends by its own limit.
        let looks = move || {
            let settings = fleetd_chat::settings::Settings::new(store.settings_root());
            let card = planned.as_ref().ok().and_then(|planned| decide_show(&planned.argv)).and_then(|id| lookups.cards.as_ref().map(|cards| (id, Arc::clone(cards))));
            let (ok, text, searched, named) = match card {
                Some((id, cards)) => match cards.read(&id) {
                    Ok(card) => {
                        if card.yes.is_some() && cfg.card_yes && phone {
                            card_sheet.lock().unwrap_or_else(|e| e.into_inner()).stage_card_read(&id, card.rev, &call_key, &card.prompt);
                        }
                        (true, card.text, false, None)
                    }
                    Err(why) => (false, why, false, None),
                },
                // It ends by its own limit; one that broke down is run again.
                None => match ahead.and_then(|prints| prints_of(&prints)) {
                    Some(prints) => prints,
                    None => look(planned, &line, &cfg, &store, &lookups, &at),
                },
            };
            let text = clip_output(&without_secrets(&text, &settings), room, searched);
            let text = if text.trim().is_empty() { "[it printed nothing]".to_owned() } else { text };
            let text = [Some(text), named].into_iter().flatten().collect::<Vec<_>>().join("\n");
            let _ = tell.send((n, result(what, started.elapsed().as_millis() as u64, ok, text)));
        };
        if std::thread::Builder::new().name("voice-run".into()).spawn(move || fleetd_infra::dutyio::fold("voice-front", looks)).is_err() {
            got[n] = Some(result(clip_chars(&lines[n], 160), 0, false, "no answer.".to_owned()));
        }
    }
    drop(tell);
    while got.iter().any(Option::is_none) && !(started.elapsed() >= HOLDS_THE_OTHERS && got.iter().flatten().any(|got| got.ok)) {
        match told.recv_timeout(Duration::from_millis(10)) {
            Ok((n, one)) => got[n] = Some(one),
            // One that broke down leaves no word.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if since.elapsed() >= LOOKS_FOR {
            if let Some(slow) = slow.take() {
                slow();
            }
        }
    }
    let ms = started.elapsed().as_millis() as u64;
    got.into_iter().zip(&lines).map(|(got, line)| got.unwrap_or_else(|| result(clip_chars(line, 160), ms, false, STILL_OUT.to_owned()))).collect()
}

/// What a command that began ahead of his turn printed, once it has.
fn prints_of(prints: &Arc<OnceLock<Look>>) -> Option<Look> {
    loop {
        match prints.get() {
            Some(look) => return Some(look.clone()),
            None if Arc::strong_count(prints) == 1 => return prints.get().cloned(),
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Behind the sentences of several leads. She told them as "Kiln: ...", and the age went with what she left out: 0 of 10 answers had
/// every age, with this line 20 of 20, where the page's word for it and six other forms of the sentence changed nothing (1-1).
const AS_THEY_STAND: &str = "[asked for all of them, read every line to him word for word, each with its \"The ... lead said ... ago\"]";

/// Runs what is planned, and makes of it what she reads.
fn look(planned: Result<Run, String>, line: &str, cfg: &FrontConfig, store: &ChatStore, lookups: &VoiceLookups, at: &OnceLock<Option<PathBuf>>) -> Look {
    match planned.and_then(|planned| Ok((read(&planned, line, cfg, store, lookups, at)?, planned))) {
        Ok((text, planned)) => {
            let read = planned.filters.iter().fold(on_his_clock(&text), |text, filter| filter.on(&text));
            let named = match [1, 2].map(|at| planned.argv.get(at).map_or("", String::as_str)) {
                ["chat", "search"] => tasks_named(&text),
                ["projects", "say"] if read.matches(" lead said ").count() > 1 => Some(AS_THEY_STAND.to_owned()),
                _ => None,
            };
            (true, read, !planned.filters.is_empty(), named)
        }
        Err(why) => (false, why, false, None),
    }
}

/// What a planned command prints.
fn read(planned: &Run, line: &str, cfg: &FrontConfig, store: &ChatStore, lookups: &VoiceLookups, at: &OnceLock<Option<PathBuf>>) -> Result<String, String> {
    match &lookups.commands {
        Some(read) => read(&planned.argv.iter().map(String::as_str).collect::<Vec<_>>(), COMMAND_LIMIT).ok_or_else(|| "no answer.".to_owned()),
        None => run(planned, line, &cfg.seat, store.fleet_global(), at.get_or_init(|| folder(store, &cfg.lead)).as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: secret: the voice runs a command that writes, or one that no agent may run
    #[test]
    fn only_a_command_that_reads_is_run_and_only_when_the_guard_of_agents_says_yes() {
        for line in [
            "fleet seat mood", "fleet seat mood lead-seat", "fleet capacity board | grep -E '^  (mode|family) '", "fleet chat read --room alpha --last 5",
            "fleet store search -- --odd words", "fab task show task/12", "fleet q lands --hours 12 --all", "fleet chat search . --seat a-seat --since 3h", "fleet --help | head -20", "fleet seat --help", "fleet projects say", "fleet projects say alpha", "cv search \"a | b\" 2>/dev/null",
            r#"fleet decide list --open --json | grep -E '^ {4}"(title|if_not)":|^ {8}"label":'"#, r#"fleet decide list --open --json | grep -E '^ {4}"context":.*word'"#,
        ] {
            assert!(plan(line).is_ok(), "{line}: {:?}", plan(line));
        }
        for line in [
            "", "fleet", "ls /", "bash -c 'fleet seat list'", "/bin/fleet seat list", "fleet seat stop lead-seat", "fleet seat mood set happy", "fleet seat mood kudos a-seat star", "fleet projects say alpha all is well", "fleet team set alpha", "fleet chat read --seat a-seat", "fleet projects list -- a b", "fleet settings set a.b 1", "fleet decide verdict 1 yes",
            "fleet projects set x", "fleet seat stop --help", "fleet seat stop lead-seat --help", "--help", "fleet land enter", "fab task close task/12", "fab release promote", "fleet seat list ; fab task close task/12", "fleet seat list > /tmp/x",
            "fleet chat read --room dm-owner", "fleet chat read --room=dm-owner", "fleet chat read --dm lead-seat", "fleet seat mood --key-file /k", "fleet chat read --deliver",
            "fab job list --client-root /home/x", "fab job get job_1 --client-root=/home/x", "fab node status --client-root /home/x", "fab capacity --client-root /home/x",
            "fleet seat list | sh", "fleet seat list | grep a b", "fleet seat mood 'open",
        ] {
            assert!(plan(line).is_err_and(|why| why.starts_with("not run: ")), "{line}");
        }
        let out = |text: &str| written_out(text).and_then(|call| command_line(&call));
        assert_eq!(out("run\n{\"command\": \"fleet projects say alpha\"}").as_deref(), Some("fleet projects say alpha"));
        assert_eq!(out("run {\"command\": \"fab task close task/12\"}"), None);
        assert_eq!(out("run {\"command\": \"fleet dm lead 'stop it'\"}"), None);
        let dir = std::env::temp_dir().join(format!("voice-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hook = |name: &str, does: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{does}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let asks = |path: &Path| guard_lets(path, "voice-front", "fleet seat list", None);
        let yes = hook("yes", "test \"$FLEET_CHAT_NAME\" = voice-front && grep -q 'fleet seat list' && echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"allow\"}}'");
        assert_eq!(asks(&yes), Ok(()));
        assert!(asks(&hook("no", "echo 'BLOCKED: not this' >&2; exit 2")).is_err_and(|why| why.contains("BLOCKED: not this")));
        assert!(asks(&hook("ask", "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"ask\"}}'")).is_err());
        assert!(asks(&hook("broken", "echo garbage")).is_err() && asks(&hook("fails", "exit 1")).is_err() && asks(&dir.join("absent")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: login: the voice asks fabd with the login every agent shares, which can stop a job
    #[test]
    fn fab_is_asked_with_the_voices_own_login_or_not_at_all() {
        let global = std::env::temp_dir().join(format!("voice-fab-login-{}", std::process::id()));
        let login = global.join(FAB_LOGIN);
        std::fs::create_dir_all(&login).unwrap();
        let asks = ["fab node status", "fab capacity", "fab job list --project alpha", "fab job get job_1"];
        let made = |line: &str| command(&plan(line).unwrap(), "voice-front", &global, None);
        let env = |made: &Command, name: &str| made.get_envs().find(|(key, _)| *key == name).map(|(_, value)| value.map(PathBuf::from));
        for line in asks {
            assert_eq!(made(line).err().as_deref(), Some("not run: the voice has no fab login yet"), "{line}: an empty folder is no login");
        }
        std::fs::write(login.join("fabd-client.json"), "{}").unwrap();
        for line in asks {
            let made = made(line).unwrap();
            assert_eq!(env(&made, "FABD_CLIENT_ROOT"), Some(Some(login.clone())), "{line}");
            assert_eq!((env(&made, "FABD_SOCKET"), env(&made, "FABD_TOKEN_FILE")), (Some(None), Some(None)), "{line}: these would go before the folder");
        }
        let words = |line: &str| made(line).unwrap().get_args().map(|w| w.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        assert_eq!(words("fab job list --project alpha"), format!("job list --client-root {} --project alpha", login.display()));
        assert_eq!(words("fab node status"), "node status");
        std::fs::remove_dir_all(&global).unwrap();
        for line in ["fab task show task/12", "fab release proofs", "fleet q lands", "cv search kiln"] {
            assert_eq!(made(line).map(|made| env(&made, "FABD_CLIENT_ROOT")), Ok(Some(None)), "{line}: this asks no fabd, and is lent no login");
        }
    }

    #[test]
    fn a_filter_keeps_what_grep_would_and_a_long_output_says_that_it_was_cut() {
        let board = "  mode claude lanes 9\nseat x mode\n  family qwen4: 40 lanes\n";
        let told = |line: &str| plan(&format!("fleet capacity board {line}")).unwrap().filters.iter().fold(board.to_owned(), |text, f| f.on(&text));
        assert_eq!(told("| grep -E '^  (mode|family) '"), "  mode claude lanes 9\n  family qwen4: 40 lanes");
        assert_eq!(told("| grep -i QWEN"), "  family qwen4: 40 lanes");
        assert_eq!(told("| grep -E '^  fam.*(9|40) lanes|nothing'"), "  family qwen4: 40 lanes");
        assert_eq!(told("| grep kiln"), "[none of its 3 lines holds that]");
        assert_eq!(told("| grep -oE '^  (mode|family) +[^ ]+|[0-9]+ lanes'"), "  mode claude\n  family qwen4:\n40 lanes");
        assert_eq!(told("| grep -c mode"), "2");
        assert_eq!(told("| grep -F '(mode'"), "[none of its 3 lines holds that]");
        assert!(plan("fleet capacity board | grep '('").is_err());
        assert_eq!(told("| grep -v mode | wc -l"), "1");
        assert_eq!(told("| head -1"), told("| head -n 1"));
        assert_eq!(told("| tail -n 1"), "  family qwen4: 40 lanes");
        let rows = format!("the first line\n{}the newest word\n", "a line of it\n".repeat(50));
        let cut = clip_output(&rows, 100, false);
        assert!(cut.starts_with("the first line\n") && cut.ends_with("the newest word") && cut.contains("characters are left out here"), "{cut}");
        assert_eq!(clip_output(&rows, 5_000, true), rows.trim_end());
        let wide = format!("{}\n", "a long matching line ".repeat(20)).repeat(10);
        let cut = clip_output(&wide, 1_500, true);
        assert!(cut.lines().count() == 10 && cut.lines().all(|line| line.chars().count() <= 151), "every line that matched stays: {cut}");
    }

    // danger: reached-people: she tells him a number that nobody ever printed
    #[test]
    fn a_number_that_stands_nowhere_is_found_and_one_that_was_read_or_counted_is_not() {
        let mut known = Known::default();
        known.read("landed 1,234 at 2026-12-31T17:35:28Z, load 2.5, 40 lanes, from 3:50 PM on, down since 6 AM");
        for said in ["1234 landed.", "It has 1,234 of them.", "At 9:35.", "The load is 2.5.", "Three, no, 4 agents.", "40 lanes.", "At 5:35 p.m.", "It is due around 4 PM.", "Since 6 am."] {
            assert_eq!(from_nowhere(said, &known), None, "{said}");
        }
        assert_eq!(from_nowhere("There are 65 free.", &known).as_deref(), Some("65"));
        assert_eq!(from_nowhere("The load is 3.5.", &known).as_deref(), Some("3.5"));
        for (said, time) in [("The next one is at 4 AM.", "4 AM"), ("It ended at 3:40 PM.", "3:40 PM"), ("From 5 AM on, 40 lanes.", "5 AM")] {
            assert_eq!(from_nowhere(said, &known).as_deref(), Some(time), "one digit of it stands somewhere, and the time does not");
        }
    }

    #[test]
    fn a_command_runs_in_the_checkout_of_the_project_the_lead_leads() {
        let root = std::env::temp_dir().join(format!("voice-folder-{}", std::process::id()));
        let global = root.join("_global");
        for name in ["alpha", "omega"] {
            std::fs::create_dir_all(root.join(name).join(".git")).unwrap();
        }
        std::fs::create_dir_all(&global).unwrap();
        let led = |seat: &str| json!({"team": {"v": 1, "members": [{"seat": seat, "family": "claude", "role": "lead"}]}});
        let write = |name: &str, projects: Value| std::fs::write(global.join(name), json!({"projects": projects}).to_string()).unwrap();
        let at = |name: &str| json!({"name": name, "path": root.join(name)});
        write("registry-authored.json", json!({"alpha": led("alpha-lead"), "bare": led("lead-seat"), "omega": led("lead-seat")}));
        write("registry.json", json!({"alpha": at("alpha"), "bare": at("bare"), "omega": at("omega")}));
        let store = ChatStore::new(global.join("chat"), &global);
        assert_eq!(folder(&store, "lead-seat"), Some(root.join("omega")));
        assert_eq!(folder(&store, "nobody"), Some(root.join("alpha")), "any checkout is better than none");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn times_are_told_by_his_clock_and_a_search_names_the_task_of_its_rows() {
        let told = on_his_clock("at 2020-07-01T19:05:09.5Z, 2020-01-02 09:07:00+00:00, 2020-01-02T09:07:00-08:00, 2020-01-02 09:07, id 512-31T1");
        assert_eq!(told, "at Jul 1 2020, 12:05 PM, Jan 2 2020, 1:07 AM, 2020-01-02T09:07:00-08:00, 2020-01-02 09:07, id 512-31T1");
        let short = on_his_clock("stale 06-15T19:00 now");
        assert!(short.starts_with("stale ") && short.ends_with("12:00 PM now"), "{short}");
        let named = tasks_named("a: task/12 is up\nb: task/7 waits\nc: task/12 again").unwrap();
        assert!(named.contains("task/12 and task/7") && named.contains("fab task show task/12 --comments"), "{named}");
        assert_eq!(tasks_named("no row names one"), None);
    }

    // danger: reached-people: he is told that somebody was told, and nobody was
    #[test]
    fn what_was_never_sent_is_not_said_to_be_sent() {
        for said in ["I sent that to the kiln lead.", "I'll tell the kiln lead right away.", "Let me pass that on to the console agent.", "I will let you know when it is done.", "Good. I'll make sure the kiln lead knows.", "The kiln lead has it.", "The lead has your word on it and carries it out; you need not press anything."] {
            assert!(not_sent(said, false), "{said}");
        }
        assert!(not_sent("I'll tell the kiln lead.", true) && !not_sent("I told the kiln lead.", true), "what went out earlier in the call may be told as past, a new promise may not");
        for said in ["It has passed every test.", "It passed.", "It has sent three letters.", "The kiln lead is asking for clay.", "It was sent to the lead yesterday.", "I cannot tell them from here.", "I'll tell you what it says.", "I will make sure to look first.", "If you want the kiln lead to have it, say so and I'll pass it along."] {
            assert!(!not_sent(said, false), "{said}");
        }
        for said in ["It's sent to the lead.", "It is sent.", "It has been passed on.", "Sent to the lead.", "Sent.", "I did send it to the lead just now."] {
            assert!(not_sent(said, false) && !not_sent(said, true), "{said}");
        }
    }

    // danger: lost-data: an order of his is taken apart wrongly and goes to nobody, or to another
    #[test]
    fn a_letter_has_one_agent_and_one_text_however_it_is_quoted() {
        for (line, to, text) in [
            ("fleet dm kiln-claude 'He wants it lit'", "kiln-claude", "He wants it lit"),
            ("fleet dm kiln-claude 'He doesn't want it lit'", "kiln-claude", "He doesn't want it lit"),
            ("fleet dm kiln lead \"light it\"", "kiln lead", "light it"),
            ("fleet dm 'kiln lead' light it", "kiln lead", "light it"),
            ("fleet dm kiln-claude light it", "kiln-claude", "light it"),
            ("fleet dm kiln-claude 'light it and the…", "kiln-claude", "light it and the"),
        ] {
            assert_eq!(letter(line), Some(Ok((to.to_owned(), text.to_owned()))), "{line}");
        }
        for line in ["fleet dm", "fleet dms", "fleet seat list"] {
            assert_eq!(letter(line), None, "{line}");
        }
        for line in ["fleet dm ", "fleet dm kiln-claude", "fleet dm --seat a 'b'", "fleet dm kiln-claude 'light it' && fab task close task/1"] {
            assert!(letter(&format!("{line} ")).is_none_or(|got| got.is_err()), "{line}");
        }
    }

    #[test]
    fn the_parts_of_two_calls_come_together_by_their_number() {
        let mut calls = Vec::new();
        gather(&mut calls, &json!([{"index": 0, "id": "a", "function": {"name": "run", "arguments": ""}}]));
        gather(&mut calls, &json!([{"index": 0, "function": {"arguments": "{\"comm"}}, {"index": 1, "id": "b", "function": {"name": "run", "arguments": "{}"}}]));
        gather(&mut calls, &json!([{"index": 0, "function": {"arguments": "and\":1}"}}]));
        assert_eq!(calls.iter().map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str())).collect::<Vec<_>>(), [("a", "run", "{\"command\":1}"), ("b", "run", "{}")]);
    }

    // danger: secret: a non-canonical --room name slips past the private-talk guard
    #[test]
    fn private_talk_room_guard_canonicalizes_room_names() {
        for line in [
            "fleet chat read --room DM-owner",
            "fleet chat read --room=DM-voice-front",
            "fleet chat read --room \"#dm-owner\"",
            "fleet chat read --room dm.owner",
            "fleet chat search foo --room DM-owner",
            "fleet chat search foo --room=#DM.owner",
        ] {
            assert!(plan(line).is_err_and(|why| why.starts_with("not run: private talk")), "{line}: {:?}", plan(line));
        }
        for line in [
            "fleet chat read --room fleet-dev --last 5",
            "fleet chat read --room dm --last 5",
            "fleet chat search foo --room dm",
        ] {
            assert!(plan(line).is_ok(), "{line}: {:?}", plan(line));
        }
    }

    // danger: reached-people: an out-of-range minute panics from_nowhere or poisons known times
    #[test]
    fn invalid_clock_times_do_not_panic_and_valid_times_still_match() {
        let mut known = Known::default();
        known.read("ports 23:80 and 11:99 PM and 17 PM and 0 AM");
        assert!(known.minutes.is_empty(), "invalid times recorded: {:?}", known.minutes);
        assert_eq!(from_nowhere("At 12 AM.", &known).as_deref(), Some("12 AM"));
        assert_eq!(from_nowhere("At 5 PM.", &known).as_deref(), Some("5 PM"));

        let mut valid = Known::default();
        valid.read("at 23:55 and 9:35 p.m. and 17:35");
        for said in ["At 12 AM.", "At 9:35 p.m.", "At 5:35 PM.", "At 17:35."] {
            assert_eq!(from_nowhere(said, &valid), None, "{said}");
        }
        // Defensively, an out-of-range minute in `Known` must never underflow or falsely match `from_nowhere`.
        let mut bogus = Known::default();
        bogus.minutes.insert(1460);
        assert_eq!(from_nowhere("At 12 AM.", &bogus).as_deref(), Some("12 AM"));
    }
}
