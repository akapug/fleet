
use super::briefing::LiveDigest;
use super::call_record::{CallTurn, HeardState};
use super::call_sheet::CallSheetStore;
use super::find::without_secrets;
use super::front::FrontRuntime;
use super::heard::SaidNear;
use super::her_words::{handed_on_by_her, offers_to_ask, only_says_she_looks, promises_later, promises_lookup_or_check, Sentences};
use super::lookups::{LookResult, VoiceLookups};
use super::outgoing::{give, talk_fallback_to_lead, Given, Giving};
use super::projects::{discover_projects, ActiveNames};
use super::prompt::talk_stream_body;
use super::say::{append_triage_ledger, say_front_spoken, PLAIN_FAILURE_LINE};
use super::settings::FrontConfig;
use super::stream::{llm_request_target, stream_with_calls, LlmPriority, Piece, StreamOutcome};
use super::text::{clip_chars, normalize_sentence, unsaid_in};
use fleetd_chat::store::ChatStore;
use fleetd_infra::child::capped_and_ended;
use fleetd_infra::regex::{python, Captures, Regex};
use fleetd_infra::time::{parse_ts_epoch, UtcTimestamp, Zone};
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("one_loop_page.txt");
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
const NO_COMMAND: &str = "no command came with that. Call run now.";
const STILL_OUT: &str = "[no answer from this one so far. Tell him what the others say, and in a few words what you could not see.]";
const NOTHING_WENT: &str = "nothing was sent to anybody in this turn, so that sentence and what came after it were not read out. Send it now with fleet dm AGENT 'TEXT', or say it as it is.";
const NOT_GIVEN_ON: &str = "he wants somebody to be told or asked, and nothing was sent. Send it now with fleet dm AGENT 'TEXT'. Only when you do not know to whom, ask him.";
const NO_ANSWER: &str = "Say your answer now, in plain sentences, from what the commands printed.";

/// The commands that only read, and how many words may follow: `fleet seat mood NAME` reads, `fleet seat mood set WORD` writes,
/// and so does `fleet projects say NAME SENTENCE`. What is not here is not run: a child of the console passes no agent's hook by
/// itself, and that hook lets writes through which only a key's own rights stop.
const READS: &[(&str, usize)] = &[
    ("fleet seat mood", 1), ("fleet seat list", 0), ("fleet seat board", 0), ("fleet seat helpers", 1), ("fleet seat who", 1), ("fleet team", 1),
    ("fleet projects", 0), ("fleet projects list", 1), ("fleet projects say", 0), ("fleet capacity board", 0), ("fleet q", MANY), ("fleet land where", MANY),
    ("fleet decide list", 0), ("fleet chat rooms", 0), ("fleet chat read", 0), ("fleet chat search", MANY), ("fleet store search", MANY),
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
const PLAYED_PAGE: &str = "voice-one-loop-page.md";
const PAGE_BYTES: u64 = 24 * 1024;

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
            if name == "--room" && value.is_some_and(|room| room.starts_with("dm-")) {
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
    // "The lead has it.", "Both have it."
    let has = words.ends_with(" has it") || words.ends_with(" have it") && !["you have it", "i have it", "we have it"].iter().any(|own| words.ends_with(own));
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
        let at = match found.get(3).map(|half| half.as_str().eq_ignore_ascii_case("p")) {
            Some(late) => hour % 12 * 60 + if late { 720 } else { 0 },
            None if hour < 24 => hour * 60 + minute.map(|_| 0)?,
            None => return None,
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
    let near = |at: u32, known: &u32| (at.abs_diff(*known)).min(1440 - at.abs_diff(*known)) <= if at % 60 == 0 { 30 } else { 0 };
    let time = times(sentence).into_iter().find(|(_, at, sure)| *sure && !known.minutes.iter().any(|minute| near(*at, minute)));
    time.map(|(said, ..)| said).or_else(|| numbers(sentence).into_iter().find(|n| !known.numbers.contains(n) && n.parse::<f64>().is_ok_and(|v| v > 12.0 || v.fract() != 0.0)))
}

fn tools() -> Value {
    json!([{"type": "function", "function": {
        "name": "run",
        "description": "Runs one fleet, fab or cv command that reads, and gives back what it prints.",
        "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
    }}])
}

/// The page of a call: the shipped one, or the one that is played in its place, a file in fleet's global folder, so that a changed
/// sentence needs no release. Behind it the names a microphone hears wrong.
fn page(global: &Path, names: &str) -> String {
    let played = fleetd_infra::fs::read_no_follow(&global.join(PLAYED_PAGE), PAGE_BYTES, false).ok().and_then(|(bytes, _)| String::from_utf8(bytes).ok());
    format!("{}\n{names}", played.as_deref().unwrap_or(PAGE).trim_end())
}

/// Every name a command takes: the projects, each with its lead, and all agents that are up, from the read the console holds.
pub(super) fn names(names: &ActiveNames, lookups: &VoiceLookups) -> String {
    let seen = lookups.agents.as_ref().and_then(|read| read()).map(|(seen, _)| seen).unwrap_or_default();
    let mut agents: Vec<&str> = seen.iter().filter(|a| a.word != "Down" && a.word != "Archived").map(|a| a.seat.as_str()).collect();
    agents.sort_unstable();
    let agents = if agents.is_empty() { String::new() } else { format!("\nThe agents: {}.", agents.join(", ")) };
    format!("The projects, each with the agent that leads it: {}.{agents}", names.led.join(", "))
}

/// The talk so far behind the page, with the commands she ran for each turn of his and the start of what they
/// printed; what he did not hear of her answers is marked in it. Of all that has two turns of his behind it only
/// the beginning is kept. An answer that stands again further down is left out where it stood first: the model
/// writes at temperature 0, and what it reads twice it says a third time, to whatever he says.
pub(super) fn messages(global: &Path, names: &str, call: &CallSheetStore, ask_id: Option<&str>) -> Vec<Value> {
    let talk = call.recent_turns(ask_id);
    let whole = talk.iter().enumerate().rev().filter(|(_, (turn, _))| turn.role == "user").nth(1).map_or(0, |(at, _)| at);
    let short = |text: &str, most: usize| if text.chars().count() > most { format!("{} [and so on]", clip_chars(text, most)) } else { text.to_owned() };
    let mut out = vec![json!({"role": "system", "content": page(global, names)})];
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

/// What stands before his words: of her last answer, what he heard and what not. Asked to go on she then tells the
/// rest, or that there is none; without it she told the old answer once more or began another look.
fn of_last_answer(call: &CallSheetStore, ask_id: &str) -> String {
    let talk = call.recent_turns(Some(ask_id));
    let from = talk.iter().rposition(|(turn, _)| turn.role == "user").map_or(0, |at| at + 1);
    let hers: Vec<&CallTurn> = talk[from..].iter().map(|(turn, _)| *turn).filter(|turn| !only_says_she_looks(&turn.text)).collect();
    if hers.is_empty() {
        return if from == 0 { String::new() } else { "; he spoke on before you had answered the words above".to_owned() };
    }
    let Some(cut) = hers.iter().position(|turn| turn.heard == HeardState::Unheard) else { return "; he heard your last answer to its end; there is no rest of it, so if he wants more, say that this was all or look up what he means".to_owned() };
    if hers[cut].cut.is_none() && !hers[cut].hung_up {
        return "; he spoke before your last answer was at its end".to_owned();
    }
    let heard: Vec<&str> = hers[..cut].iter().map(|turn| turn.text.as_str()).chain(hers[cut].cut.as_ref().map(|cut| cut.heard.as_str())).filter(|part| !part.is_empty()).collect();
    let (whole, heard) = (hers.iter().map(|turn| turn.text.as_str()).collect::<Vec<_>>().join(" "), heard.join(" "));
    match whole.strip_prefix(heard.as_str()) {
        Some(rest) if !heard.is_empty() => format!("; of your last answer he heard only up to {heard:?}; not heard: {:?}", rest.trim()),
        _ => format!("; he heard nothing of your last answer: {whole:?}"),
    }
}

/// What a turn asks; a warm-up sends the same with one token to write, so that the server has the page and the talk read.
pub(super) fn body(cfg: &FrontConfig, messages: &[Value], warm: bool) -> Value {
    let mut body = talk_stream_body(&cfg.model, if warm { 1 } else { MAX_TOKENS }, messages.to_vec());
    body["tools"] = tools();
    if warm {
        body["stream"] = json!(false);
    }
    body
}

/// One turn of his. Every sentence is a row as soon as it is whole; the commands run while it is spoken. Once he speaks over it
/// or says something new, the stream, the commands and all that was still to be said are dropped, but not an order of his.
/// -> what went out of his; None when the words were not for her: nothing was said or run.
#[allow(clippy::too_many_arguments)]
pub(super) fn answer(
    store: &ChatStore, owner_name: &str, words: &str, names: &ActiveNames, giving: &Giving, digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime, my_seq: u64, started: Instant, mut near: Option<SaidNear>,
) -> Option<Vec<Given>> {
    let (mut messages, last_answer, said_before, ran_before, sent_before) = {
        let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        // What he did not hear of it may be said again.
        let heard = call.recent_turns(Some(&digest.ask_id)).into_iter().filter(|(turn, _)| turn.role != "user" && turn.heard != HeardState::Unheard);
        let said: HashSet<String> = heard.map(|(turn, _)| normalize_sentence(&turn.text)).collect();
        let sent: Vec<String> = call.runs().flatten().filter(|(_, got)| got.starts_with("sent: ")).map(|(line, _)| line.clone()).collect();
        let ran: Vec<Vec<String>> = call.runs().map(|runs| runs.iter().map(|(line, _)| line.clone()).collect()).collect();
        (messages(store.fleet_global(), &self::names(names, &rt.lookups), &call, Some(&digest.ask_id)), of_last_answer(&call, &digest.ask_id), said, ran, sent)
    };
    // By microphone a sentence that begins small is the rest of the one before.
    let rest = if digest.heard.is_some() && words.starts_with(char::is_lowercase) { "; these words are the rest of the sentence he had begun before" } else { "" };
    messages.push(json!({"role": "user", "content": format!("[it is {}; you hear him{last_answer}{rest}] {words}", crate::outward::pacific(super::call_record::now_epoch_ms() as f64 / 1000.0))}));
    // A command in the talk counts too: "in the last 24 hours" stands in what she asked.
    let mut known = Known::default();
    messages.iter().skip(1).for_each(|m| known.read(&format!("{} {}", m["content"].as_str().unwrap_or_default(), m["tool_calls"])));
    let dropped = || {
        rt.closing.load(Ordering::SeqCst) || rt.turn_seq.load(Ordering::SeqCst) != my_seq || rt.call.lock().unwrap_or_else(|e| e.into_inner()).is_cut_in(&digest.ask_id)
    };
    let first_timeout = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
    let (mut row1_ms, mut spoken, mut ran) = (None, Vec::<String>::new(), Vec::<LookResult>::new());
    let (mut why, mut again, mut tries, mut round, mut called, folder) = ("one loop", 0, None, 0, None, Arc::new(OnceLock::new()));
    // What she wrote and nobody heard, each with its reason: the turn's line in the ledger has it.
    let mut kept_back: Vec<String> = Vec::new();
    let mut told_last = false;
    let (mut given, mut wrote, mut told_to_send) = (Vec::<Given>::new(), false, false);
    let asked_in_call = rt.call.lock().unwrap_or_else(|e| e.into_inner()).has_asked();
    loop {
        let last_round = round == ROUNDS || tries == Some(0);
        if last_round && !std::mem::replace(&mut told_last, true) {
            messages.push(json!({"role": "user", "content": "[from the program, not from him: no more commands in this turn. Tell him now what you found, or what you could not see.]"}));
        }
        let mut body = body(cfg, &messages, false);
        if last_round {
            body["tool_choice"] = json!("none");
        }
        let (mut text, mut calls, mut last, from) = (String::new(), Vec::new(), String::new(), spoken.len());
        // The beginning of an answer that is one of hers from before, word for word: it waits for what comes behind it.
        let mut old = String::new();
        // Why a sentence, and all behind it, was not read out: the model is told, and asked once more.
        let mut held: Option<String> = None;
        // Another "let me ..." of this turn: nobody hears it when a command follows it.
        let mut waits: Option<String> = None;
        let (mut not_for_her, mut writes, mut whole) = (false, Sentences::default(), Vec::new());
        let (enough, silent) = (Cell::new(false), Cell::new(spoken.is_empty()));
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
                let nothing_new = again == 0 && given.is_empty() && !looks(&sentence) && spoken.iter().all(|said| only_says_she_looks(said)) && said_before.contains(&normalize_sentence(&sentence));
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
                held = if let Some(number) = from_nowhere(&sentence, &known) {
                    Some(format!("the sentence with {number} and what came after it were not read out, because that number stands in nothing you have read. Look it up, or say it without the number."))
                } else if given.is_empty() && not_sent(&sentence, asked_in_call) {
                    Some(NOTHING_WENT.to_owned())
                } else {
                    None
                };
                if let Some(why) = &held {
                    kept_back.push(format!("{sentence} [held: {}]", clip_chars(why, 60)));
                }
                let new = unsaid_in(&spoken, &sentence);
                if held.is_none() && !new.trim().is_empty() {
                    silent.set(false);
                    digest.said_to_her();
                    say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, new.trim());
                }
            }
        };
        let outcome = match rt.gate.acquire(LlmPriority::OwnerTurn(my_seq), first_timeout) {
            None => StreamOutcome::FailedBeforeFirstSentence("voice line busy".into()),
            Some(_permit) => {
                let (endpoint, headers) = llm_request_target(cfg, LlmPriority::OwnerTurn(my_seq));
                stream_with_calls(&rt.gate, &endpoint, &body, &headers, first_timeout, WRITES_FOR, || !dropped() && !enough.get(), |piece| match piece {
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
                })
            }
        };
        let outcome = if enough.get() { StreamOutcome::Complete } else { outcome };
        if matches!(outcome, StreamOutcome::Complete) {
            writes.finish(&mut whole);
        }
        take(&mut whole, &mut not_for_her, false);
        // Nothing runs before it is known that he spoke to her.
        if not_for_her || row1_ms.is_none() && near.take().is_some_and(SaidNear::holds) {
            return None;
        }
        if writes.broken {
            kept_back.push(format!("[no speech: {}]", clip_chars(&text, 300)));
        }
        if dropped() {
            why = "one loop: he spoke";
            break;
        }
        if let StreamOutcome::FailedBeforeFirstSentence(e) | StreamOutcome::FailedMidStream(e) = outcome {
            if spoken.is_empty() && ran.is_empty() {
                talk_fallback_to_lead(store, owner_name, words, digest, cfg, rt, started, None, &format!("model timeout or error: {e}"), false);
                return Some(Vec::new());
            }
            why = "one loop: the model broke off";
            digest.said_to_her();
            say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, PLAIN_FAILURE_LINE);
            break;
        }
        if held.is_none() && !old.is_empty() {
            if calls.is_empty() && word_count(&old) >= SAID_BEFORE_WORDS {
                kept_back.push(format!("{old} [held: said before]"));
                held = Some(say_no_old_answer(words, !ran.is_empty()));
            } else {
                digest.said_to_her();
                say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, &old);
            }
        }
        let mut lines = HashSet::new();
        calls.retain(|call| !last_round && !call.name.is_empty() && lines.insert(call.arguments.clone()));
        if calls.is_empty() {
            // She said that she looks and called nothing, or wrote the call as words.
            let promised = writes.broken || if ran.is_empty() { promises_lookup_or_check(&text) } else { only_says_she_looks(&last) };
            held = held.or_else(|| promised.then(|| NO_COMMAND.to_owned()));
            if let Some(waits) = waits.filter(|_| held.is_none()) {
                say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, &waits);
            }
            held = held.or_else(|| spoken.iter().all(|said| only_says_she_looks(said)).then(|| NO_ANSWER.to_owned()));
            let must = giving.must && giving.no.is_none() && !wrote && !last.trim_end().ends_with('?');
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
                    digest.said_to_her();
                    say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, LET_ME_LOOK);
                }
            };
            // Letters go at once and in her order; the rest runs side by side.
            let mut sent = Vec::new();
            for call in &calls {
                let line = command_line(call).unwrap_or_default();
                sent.push(letter(&line).filter(|_| call.name == "run").map(|letter| {
                    wrote = true;
                    let (at, what) = (Instant::now(), clip_chars(&line, 160));
                    let read = letter.and_then(|(to, hers)| match sent_before.contains(&what) && giving.his.before.is_empty() {
                        // A letter copies itself like an answer does. The rest of a sentence, or his yes to an offer, sends more of his words.
                        true => Err("not sent: this went out for other words of his. If his words now want something sent, write that.".to_owned()),
                        false => give(store, owner_name, giving, digest, cfg, rt, &to, &hers, &mut given),
                    });
                    LookResult { what, ms: at.elapsed().as_millis() as u64, ok: read.is_ok(), text: read.unwrap_or_else(|why| why), source: "run".to_owned() }
                }));
            }
            held = held.filter(|held| given.is_empty() || held != NOTHING_WENT);
            let got = run_all(&calls, sent, &ran, cfg, rt, store, &folder, called.unwrap_or(started), slow);
            // What the program said for her stands in the talk as hers.
            if text.trim().is_empty() && spoken.len() > from {
                text = spoken[from..].join(" ");
            }
            messages.push(json!({"role": "assistant", "content": text, "tool_calls": asked}));
            for (call, got) in calls.iter().zip(got) {
                known.read(&format!("{} {}", got.what, got.text));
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
    // His order goes out though he spoke on, or she would not send it: to whom he named, else to the lead.
    if giving.must && giving.no.is_none() && !wrote && !spoken.last().is_some_and(|said| said.ends_with('?')) && !rt.closing.load(Ordering::SeqCst) {
        let got = give(store, owner_name, giving, digest, cfg, rt, giving.to.as_deref().unwrap_or("lead"), "", &mut given);
        why = "one loop: given on by the code";
        if !dropped() {
            digest.said_to_her();
            let line = got.map_or_else(|why| format!("I could not pass that on: {}", why.trim_start_matches("not sent: ")), |_| String::new());
            let line = given.last().map_or(line, |one| format!("I passed that on to {}.", one.label.replacen("The ", "the ", 1)));
            say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, &line);
        }
    }
    if !ran.is_empty() {
        let runs = ran.iter().map(|got| (got.what.clone(), clip_chars(&got.text, KEPT_CHARS))).collect();
        rt.call.lock().unwrap_or_else(|e| e.into_inner()).note_runs(&digest.ask_id, runs);
    }
    // Not a word, or none but that she looks.
    if spoken.iter().all(|said| only_says_she_looks(said)) && !dropped() {
        why = "one loop: nothing to say";
        digest.said_to_her();
        let line = match given.last() {
            Some(one) => format!("{} has it.", one.label),
            None if ran.is_empty() => PLAIN_FAILURE_LINE.to_owned(),
            None if ran.iter().all(|got| letter(&got.what).is_some()) => "I have sent nothing. Tell me once more what should go out, and to whom.".to_owned(),
            None => "I looked, and I have no good answer to that.".to_owned(),
        };
        say_front_spoken(store, cfg, digest, rt, started, &mut row1_ms, &mut spoken, &line);
    }
    let ms = started.elapsed().as_millis() as u64;
    let (row, seat) = given.first().map_or((None, cfg.seat.as_str()), |one| (Some(one.row.as_str()), one.seat.as_str()));
    append_triage_ledger(store, &digest.ask_id, row, words, seat, &[], Some(1.0), false, why, ms, row1_ms.unwrap_or(ms), &ran, &spoken.join(" "), &kept_back.join(" | "));
    Some(given)
}

/// Of an answer to earlier words of his: what the model is told. His words stand in it, for without them it takes the next old answer.
fn say_no_old_answer(words: &str, looked: bool) -> String {
    let from = if looked { ", from what the commands printed" } else { "" };
    format!("he has heard that from you before, so it was not read out. His words now: {words:?}. Answer them{from}. If he asks to hear the same again, say it again; if he wants the rest of it, there is none: tell him that in a few words.")
}

fn command_line(call: &Call) -> Option<String> {
    serde_json::from_str::<Value>(&call.arguments).ok()?["command"].as_str().map(str::to_owned)
}

/// The commands of one round side by side, in their order; one that `ran` in this turn already is not run again. `slow` is called
/// once when they take longer than [`LOOKS_FOR`] from `since` on. What `got` holds already is not run. Of one still out after [`HOLDS_THE_OTHERS`] she reads just that.
#[allow(clippy::too_many_arguments)]
fn run_all(calls: &[Call], mut got: Vec<Option<LookResult>>, ran: &[LookResult], cfg: &FrontConfig, rt: &FrontRuntime, store: &ChatStore, at: &Arc<OnceLock<Option<PathBuf>>>, since: Instant, slow: impl FnOnce()) -> Vec<LookResult> {
    let room = (ROUND_CHARS / calls.len().max(1)).min(OUTPUT_CHARS);
    let result = |what: String, ms: u64, ok: bool, text: String| LookResult { what, ms, ok, text, source: "run".to_owned() };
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
        // Not scoped: one that nobody waits for any more ends by its own limit.
        let looks = move || {
            let settings = fleetd_chat::settings::Settings::new(store.settings_root());
            let (ok, text, searched, named) = match planned.and_then(|planned| Ok((read(&planned, &line, &cfg, &store, &lookups, &at)?, planned))) {
                Ok((text, planned)) => {
                    let named = planned.argv.starts_with(&["fleet", "chat", "search"].map(str::to_owned)).then(|| tasks_named(&text)).flatten();
                    (true, planned.filters.iter().fold(on_his_clock(&text), |text, filter| filter.on(&text)), !planned.filters.is_empty(), named)
                }
                Err(why) => (false, why, false, None),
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
            "fleet store search -- --odd words", "fab task show task/12", "fleet q lands --hours 12 --all", "fleet chat search . --seat a-seat --since 3h", "fleet --help | head -20", "fleet seat --help", "fleet projects say", "cv search \"a | b\" 2>/dev/null",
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
        for said in ["I sent that to the kiln lead.", "I'll tell the kiln lead right away.", "Let me pass that on to the console agent.", "I will let you know when it is done.", "Good. I'll make sure the kiln lead knows.", "The kiln lead has it."] {
            assert!(not_sent(said, false), "{said}");
        }
        assert!(not_sent("I'll tell the kiln lead.", true) && !not_sent("I told the kiln lead.", true), "what went out earlier in the call may be told as past, a new promise may not");
        for said in ["The kiln lead is asking for clay.", "It was sent to the lead yesterday.", "I cannot tell them from here.", "I'll tell you what it says.", "I will make sure to look first.", "If you want the kiln lead to have it, say so and I'll pass it along."] {
            assert!(!not_sent(said, false), "{said}");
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
}
