
use fleetd_chat::meld::block::shlex_quote;
use serde_json::{Map, Value};

pub fn task_usage() -> &'static str {
    crate::argv_usage::section("task")
}

const SWITCHES: [&str; 12] = [
    "--all",
    "--all-projects",
    "--apply",
    "--close",
    "--force",
    "--json",
    "--mine",
    "--open-children-stay",
    "--producer",
    "--whole",
    "-h",
    "--help",
];
const VALUED: [&str; 41] = [
    "--act",
    "--add-label",
    "--affects",
    "--because",
    "--brief",
    "--cause",
    "--criterion",
    "--due",
    "--event-id",
    "--evidence",
    "--go-live-down",
    "--hold",
    "--kind",
    "--ledger",
    "--move-to",
    "--note",
    "--on",
    "--owner",
    "--priority",
    "--project",
    "--reason",
    "--recheck",
    "--ref",
    "--release",
    "--remove-label",
    "--repo",
    "--role",
    "--title",
    "--why",
    "--do",
    "--where",
    "--takes",
    "--if-not",
    "--asked-before",
    "--tried",
    "--waits-for",
    "--after",
    "--look",
    "--look-must",
    "--limit",
    "--words",
];

pub use fleetd_infra::argv::asks_help;

/// Where a comment's words go, for the refusals of a call that put them somewhere else.
pub(crate) const COMMENT_FORM: &str = "the words follow the id: fab task comment task/N WORDS";

pub struct FlagSpec {
    pub switches: &'static [&'static str],
    pub valued: &'static [&'static str],
    pub rest: &'static [&'static str],
}

const TASK_SPEC: FlagSpec = FlagSpec {
    switches: &SWITCHES,
    valued: &VALUED,
    rest: &[],
};

pub const SUBVERB_FLAGS: &[(&str, FlagSpec)] = &[
    ("show", FlagSpec { switches: &["--json", "--whole", "--comments", "--all"], valued: &["--ledger", "--project", "--limit", "--repo"], rest: &[] }),
    ("list", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--moved", "--json", "--evidence", "--comments"], valued: &["--owner", "--project", "--words", "--limit", "--since"], rest: &[] }),
    ("history", FlagSpec { switches: &["--json"], valued: &[], rest: &[] }),
    ("priorities", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--json"], valued: &["--owner", "--project", "--limit"], rest: &[] }),
    ("health", FlagSpec { switches: &["--all-projects", "--json"], valued: &["--project"], rest: &[] }),
    ("burn", FlagSpec { switches: &["--json"], valued: &["--since", "--project"], rest: &[] }),
    ("handoff", FlagSpec { switches: &[], valued: &["--because", "--project"], rest: &[] }),
    ("reopen", FlagSpec { switches: &[], valued: &["--because"], rest: &[] }),
    ("claim", FlagSpec { switches: &["--force", "--apply"], valued: &["--because", "--reason"], rest: &[] }),
    ("add", FlagSpec {
        switches: &[],
        valued: &["--act", "--due", "--recheck", "--owner", "--priority", "--title", "--criterion", "--ref", "--affects", "--go-live-down", "--project", "--intent", "--waits-for", "--after", "--do", "--where", "--takes", "--if-not", "--tried", "--look", "--look-must"],
        rest: &[],
    }),
    ("comment", FlagSpec { switches: &["--stdin"], valued: &["--project"], rest: &[] }),
    ("close", FlagSpec { switches: &["--open-children-stay"], valued: &["--repo", "--because", "--cause", "--learned", "--ended"], rest: &[] }),
    ("observed", FlagSpec { switches: &["--close", "--open-children-stay"], valued: &["--evidence", "--repo", "--cause", "--learned", "--ended"], rest: &[] }),
    ("update", FlagSpec { switches: &[], valued: &["--priority", "--project", "--due", "--recheck", "--add-label", "--remove-label", "--because", "--ref", "--criterion", "--replace-criterion", "--intent", "--waits-for", "--after", "--do", "--where", "--takes", "--if-not", "--tried", "--asked-before", "--look", "--look-must"], rest: &[] }),
    ("standdown", FlagSpec { switches: &[], valued: &["--until", "--end", "--ends"], rest: &[] }),
    ("report", FlagSpec {
        switches: &["--producer"],
        valued: &["--cause", "--event-id", "--priority", "--project", "--note", "--kind", "--owner", "--act", "--due", "--recheck", "--ref", "--intent"],
        rest: &[],
    }),
    ("place", FlagSpec {
        switches: &[],
        valued: &["--on", "--move-to", "--hold", "--role", "--brief", "--release", "--why", "--wait-for"],
        rest: &[],
    }),
];

pub fn close_call(args: &[String], own: Option<&str>) -> String {
    let (mut id, mut sha, mut seen, mut zero) = (None, None, None, None);
    let mut words = args.iter().flat_map(|a| match a.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => vec![flag, value],
        _ => vec![a.as_str()],
    });
    while let Some(word) = words.next() {
        match word {
            "--ref" | "--sha" | "--note" | "--comment" | "--because" | "--open-children-stay" | "--" => {}
            flag if flag.starts_with("--") => { words.next(); }
            text if text.starts_with("SEEN") => seen = Some(text),
            text if crate::verbs::close::zero_reason(text) => zero = Some(text),
            text if id.is_none() => id = Some(text),
            text if (7..=40).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit()) => sha = sha.or(Some(text)),
            _ => {}
        }
    }
    let id = id.unwrap_or("task/N");
    match zero {
        Some(reason) => format!("fab task close {id} {}", shlex_quote(reason)),
        None => format!("fab task close {id} {} {}", sha.or(own).unwrap_or("FULL-SHA"),
            shlex_quote(seen.unwrap_or("SEEN: I ran \"...\", it said \"...\""))),
    }
}

/// `fab task close ID SHA --note WORDS` (or `--comment`) says the closing words, and `--ref`/`--sha` COMMIT the commit: the
/// same argv without the flag, so the same checks judge it. The commit goes right after the id. None: a value that cannot
/// stand there (a path as `--ref`, no value).
pub fn close_words(args: &[String]) -> Option<Vec<String>> {
    let close_valued = SUBVERB_FLAGS
        .iter()
        .find(|(name, _)| *name == "close")
        .map_or(&[][..], |(_, spec)| spec.valued);
    let (mut kept, mut commits, mut dash_notes, mut words) = (Vec::new(), Vec::new(), Vec::new(), args.iter());
    let mut saw_ddash = false;
    while let Some(word) = words.next() {
        let (flag, inline) = word.split_once('=').map_or((word.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--" => {
                saw_ddash = true;
                kept.push(word.clone());
                kept.extend(words.by_ref().cloned());
            }
            "--ref" | "--sha" | "--note" | "--comment" => {
                let value = match inline {
                    Some(v) => Some(v).filter(|v| !v.trim().is_empty())?,
                    None => words.next().map(String::as_str).filter(|v| {
                        !v.trim().is_empty()
                            && (!v.starts_with("--")
                                || (matches!(flag, "--note" | "--comment") && v.contains(char::is_whitespace)))
                    })?,
                };
                if matches!(flag, "--note" | "--comment") {
                    if value.starts_with('-') {
                        dash_notes.push(value.to_owned());
                    } else {
                        kept.push(value.to_owned());
                    }
                } else if (7..=40).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    commits.push(value.to_owned());
                } else {
                    return None;
                }
            }
            _ => {
                kept.push(word.clone());
                if inline.is_none() && close_valued.contains(&flag) {
                    if let Some(val) = words.next() {
                        kept.push(val.clone());
                    }
                }
            }
        }
    }
    if !commits.is_empty() {
        let mut i = 0;
        let mut literal = false;
        let mut id_at = None;
        while i < kept.len() {
            let word = kept[i].as_str();
            if literal || !word.starts_with('-') || word == "-" {
                id_at = Some(i);
                break;
            }
            if word == "--" {
                literal = true;
                i += 1;
                continue;
            }
            let (flag, inline) = word.split_once('=').map_or((word, None), |(f, v)| (f, Some(v)));
            i += if inline.is_none() && close_valued.contains(&flag) { 2 } else { 1 };
        }
        let at = id_at?;
        kept.splice(at + 1..at + 1, commits);
    }
    if !dash_notes.is_empty() {
        if !saw_ddash {
            kept.push("--".to_owned());
        }
        kept.extend(dash_notes);
    }
    Some(kept)
}

/// The refusal of the first flag `fab task <subverb>` does not read, before anything runs; None when every flag either the subverb reads or another leg reads.
pub fn unknown_flag(args: &[String]) -> Option<String> {
    let sub = args.first().map(String::as_str);
    let spec = sub
        .and_then(|sub| SUBVERB_FLAGS.iter().find(|(name, _)| *name == sub).map(|(_, spec)| spec))
        .unwrap_or(&TASK_SPEC);
    let prog = match sub {
        Some(sub) => format!("fab task {sub}"),
        None => "fab task".to_owned(),
    };
    let mut i = 1;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--" {
            break;
        }
        if let Some(long) = word.strip_prefix("--") {
            let (name, eq) = match long.split_once('=') {
                Some((name, _)) => (format!("--{name}"), true),
                None => (word.to_owned(), false),
            };
            let in_pool = SWITCHES.contains(&name.as_str()) || VALUED.contains(&name.as_str());
            let in_spec =
                spec.switches.contains(&name.as_str()) || spec.valued.contains(&name.as_str());
            if eq && (in_pool || in_spec) {
                return Some(format!(
                    "unknown flag {word} for '{prog}'; write it `{name} VALUE`: {prog} reads no `=` form"
                ));
            }
            // A flag TASK_USAGE names nowhere would exit 0 having been ignored; refuse it in the subverb's own words.
            if !in_pool && !in_spec {
                let known: Vec<&str> = spec.switches
                    .iter()
                    .chain(spec.valued)
                    .copied()
                    .filter(|f| *f != "-h" && *f != "--help")
                    .collect();
                let said = match fleetd_infra::argv::close_match(name.as_str(), &known, 0.6) {
                    Some(near) => format!("did you mean: {near}"),
                    None if known.is_empty() => format!("{prog} takes no flags"),
                    None => format!("{prog} takes {}", known.join(", ")),
                };
                let way = if sub == Some("comment") { format!("; {COMMENT_FORM}") } else { String::new() };
                let close_way = if sub == Some("close") { format!("; the whole call that works, filled from what you typed: {}", close_call(&args[1..], None)) } else { String::new() };
                return Some(format!("unknown flag {word} for '{prog}'; {said}{way}{close_way}"));
            }
            if VALUED.contains(&name.as_str()) || spec.valued.contains(&name.as_str()) {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    None
}

pub fn guard(
    verb: &str,
    args: &[String],
    spec: &FlagSpec,
    text_at: fn(&str) -> Option<usize>,
) -> Option<String> {
    let (sub, rest) = match args.first() {
        Some(first) if !first.starts_with('-') => (Some(first.as_str()), &args[1..]),
        _ => (None, args),
    };
    let named = sub.filter(|s| {
        s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    });
    let prog = match named {
        Some(sub) => format!("{verb} {sub}"),
        None => verb.to_owned(),
    };
    let mut switches: Vec<&str> = spec.switches.to_vec();
    switches.extend(["-h", "--help"]);
    fleetd_infra::argv::unknown_flag(&prog, rest, &switches, spec.valued, text_at(sub.unwrap_or("")), spec.rest)
}

pub(crate) fn suggest(word: &str, known: &[&str]) -> String {
    fleetd_infra::argv::suggest(word, known)
}

/// One flag `fab task`'s taker reads: the word, the field it fills, and whether it takes a value or collects several.
pub struct Flag(pub &'static str, pub &'static str, pub Arity);

#[derive(Clone, Copy, PartialEq)]
pub enum Arity {
    Switch,
    Value,
    Many,
}

pub const TASK_FLAGS: [Flag; 38] = [
    Flag("--json", "json", Arity::Switch),
    Flag("--whole", "whole", Arity::Switch),
    Flag("--comments", "comments", Arity::Switch),
    Flag("--words", "words", Arity::Value),
    Flag("--limit", "limit", Arity::Value),
    Flag("--all", "all", Arity::Switch),
    Flag("--owner", "owner", Arity::Value),
    Flag("--mine", "mine", Arity::Switch),
    Flag("--moved", "moved", Arity::Switch),
    Flag("--project", "project", Arity::Value),
    Flag("--because", "because", Arity::Value),
    Flag("--force", "force", Arity::Switch),
    Flag("--reason", "reason", Arity::Value),
    Flag("--apply", "apply", Arity::Switch),
    Flag("--all-projects", "all_projects", Arity::Switch),
    Flag("--act", "next", Arity::Value),
    Flag("--due", "due", Arity::Value),
    Flag("--recheck", "recheck", Arity::Value),
    Flag("--priority", "priority", Arity::Value),
    Flag("--title", "title", Arity::Value),
    Flag("--criterion", "criteria", Arity::Many),
    Flag("--ref", "refs", Arity::Many),
    Flag("--ledger", "ledger", Arity::Value),
    Flag("--affects", "affects", Arity::Many),
    Flag("--go-live-down", "go_live_down", Arity::Value),
    Flag("--evidence", "evidence", Arity::Switch),
    Flag("--intent", "intent", Arity::Value),
    Flag("--waits-for", "waits_for", Arity::Value),
    Flag("--after", "after", Arity::Many),
    Flag("--do", "do", Arity::Value),
    Flag("--where", "where", Arity::Value),
    Flag("--takes", "takes", Arity::Value),
    Flag("--if-not", "if_not", Arity::Value),
    Flag("--tried", "tried", Arity::Value),
    Flag("--look", "look", Arity::Value),
    Flag("--look-must", "look_must", Arity::Value),
    Flag("--since", "since", Arity::Value),
    Flag("--repo", "repo", Arity::Value),
];

pub fn take(args: &[String], flags: &[Flag]) -> Result<(Map<String, Value>, Vec<String>), String> {
    let (mut fields, mut words) = (Map::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let Some(Flag(word, key, arity)) = flags.iter().find(|f| f.0 == args[i]) else {
            words.push(args[i].clone());
            i += 1;
            continue;
        };
        if *arity == Arity::Switch {
            fields.insert((*key).into(), Value::Bool(true));
            i += 1;
            continue;
        }
        let Some(value) = args.get(i + 1) else {
            return Err(format!("{word} wants a value"));
        };
        if *arity == Arity::Many {
            push_field(&mut fields, key, Value::from(value.as_str()));
        } else {
            fields.insert((*key).into(), Value::from(value.as_str()));
        }
        i += 2;
    }
    Ok((fields, words))
}

/// One option of an argparse verb: its spelling, its dest, whether it takes a value, and whether it is required.
pub struct Opt(pub &'static str, pub &'static str, pub bool, pub bool);

/// What an argparse verb read: options by dest, the id, and the text words.
pub struct Parsed {
    pub opts: Map<String, Value>,
    pub id: Option<String>,
    pub text: Vec<String>,
}

pub fn parse(args: &[String], opts: &[Opt], text: bool) -> Result<Parsed, String> {
    parse_with(args, opts, text, &|_, _| None)
}

/// `parse` with argparse's `choices`: `refused(dest, value)` names a value its option does not take, refused as the
/// option is read, before a missing or stray argument is.
pub fn parse_with(
    args: &[String],
    opts: &[Opt],
    text: bool,
    refused: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Parsed, String> {
    parse_with_appends(args, opts, text, &[], refused)
}

/// `parse_with` where options whose dest is listed in `appends` collect repeated occurrences into an array.
pub fn parse_with_appends(
    args: &[String],
    opts: &[Opt],
    text: bool,
    appends: &[&str],
    refused: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Parsed, String> {
    parse_with_appends_opt(args, opts, text, false, appends, refused)
}

/// `parse_with_appends` where a positional text word is OPTIONAL (`optional_text`): it is collected when given but is not required.
pub fn parse_with_appends_opt(
    args: &[String],
    opts: &[Opt],
    text: bool,
    optional_text: bool,
    appends: &[&str],
    refused: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Parsed, String> {
    let (got, mut positional, mut unknown) = scan(args, opts, appends, refused)?;
    let mut missing: Vec<&str> = Vec::new();
    let id = (!positional.is_empty()).then(|| positional.remove(0));
    if id.is_none() {
        missing.push("id");
    }
    let words = if text || optional_text {
        std::mem::take(&mut positional)
    } else {
        Vec::new()
    };
    if text && !optional_text && words.is_empty() {
        missing.push("text");
    }
    for Opt(spelled, dest, _, required) in opts {
        if *required && !got.contains_key(*dest) {
            missing.push(spelled);
        }
    }
    unknown.extend(positional);
    // A flag refused bare left the caller to guess the form (`update --next`, whose word is `--act`): name what is taken.
    let flagged = unknown.iter().any(|w| w.starts_with('-'));
    finish_parse(got, id, words, &missing, &unknown).map_err(|e| {
        if !flagged || !e.starts_with("unrecognized arguments") {
            return e;
        }
        let takes: Vec<&str> = opts.iter().map(|o| o.0).collect();
        format!("{e}; the flags it takes: {}", takes.join(" "))
    })
}

pub fn parse_titled(args: &[String], opts: &[Opt], appends: &[&str]) -> Result<Parsed, String> {
    let (got, positional, unknown) = scan(args, opts, appends, &|_, _| None)?;
    let mut missing: Vec<&str> = opts.iter().filter(|o| o.3 && !got.contains_key(o.1)).map(|o| o.0).collect();
    if positional.is_empty() {
        missing.push("title");
    }
    finish_parse(got, None, positional, &missing, &unknown)
}

fn push_field(map: &mut Map<String, Value>, key: &str, value: Value) {
    if let Value::Array(items) = map.entry(key).or_insert_with(|| Value::Array(Vec::new())) {
        items.push(value);
    }
}

fn finish_parse(
    opts: Map<String, Value>,
    id: Option<String>,
    text: Vec<String>,
    missing: &[&str],
    unknown: &[String],
) -> Result<Parsed, String> {
    if !missing.is_empty() {
        return Err(format!("the following arguments are required: {}", missing.join(", ")));
    }
    if !unknown.is_empty() {
        return Err(format!("unrecognized arguments: {}", unknown.join(" ")));
    }
    Ok(Parsed { opts, id, text })
}

/// The words argparse reads: options by dest (an `appends` dest gathers a list), the positionals, and the unknown flags.
type Scanned = (Map<String, Value>, Vec<String>, Vec<String>);

fn scan(
    args: &[String],
    opts: &[Opt],
    appends: &[&str],
    refused: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Scanned, String> {
    let (mut got, mut positional, mut unknown) = (Map::new(), Vec::new(), Vec::new());
    let mut literal = false;
    let mut i = 0;
    while i < args.len() {
        let word = &args[i];
        i += 1;
        if literal || !word.starts_with('-') || word == "-" {
            positional.push(word.clone());
            continue;
        }
        if word == "--" {
            literal = true;
            continue;
        }
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_owned())),
            _ => (word.as_str(), None),
        };
        let Some(Opt(spelled, dest, valued, _)) = opts.iter().find(|o| o.0 == name) else {
            unknown.push(word.clone());
            continue;
        };
        if !valued {
            if let Some(val) = inline {
                return Err(format!(
                    "argument {spelled}: ignored explicit argument {}",
                    crate::text::repr(&val)
                ));
            }
            got.insert((*dest).into(), Value::Bool(true));
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => match args.get(i) {
                Some(v) if !v.starts_with('-') || v.len() == 1 => {
                    i += 1;
                    v.clone()
                }
                _ => return Err(format!("argument {spelled}: expected one argument")),
            },
        };
        if let Some(why) = refused(dest, &value) {
            return Err(format!("argument {spelled}: {why}"));
        }
        if appends.contains(dest) {
            push_field(&mut got, dest, Value::from(value));
        } else {
            got.insert((*dest).into(), Value::from(value));
        }
    }
    Ok((got, positional, unknown))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_guard_parses_usage_and_rejects_unknown_flags() {
        assert_eq!(
            unknown_flag(&w(&["add", "x", "--act", "--frob"])),
            None,
            "a valued flag takes the next word"
        );
        assert!(unknown_flag(&w(&["add", "--frobnicate"]))
            .unwrap()
            .starts_with("unknown flag --frobnicate for 'fab task add'; "));
        assert_eq!(
            unknown_flag(&w(&["list", "--mien"])).unwrap(),
            "unknown flag --mien for 'fab task list'; did you mean: --mine"
        );
        assert_eq!(
            unknown_flag(&w(&["add", "--due=1h"])).unwrap(),
            "unknown flag --due=1h for 'fab task add'; write it `--due VALUE`: fab task add reads no `=` form"
        );
        assert_eq!(
            unknown_flag(&w(&["comment", "task/1", "--", "--anything"])),
            None
        );
        assert_eq!(
            unknown_flag(&w(&["comment", "task/1", "--stdin"])),
            None,
            "comment --stdin must pass the guard"
        );
    }

    #[test]
    fn argparse_shapes_answer_in_argparse_words() {
        let opts = [
            Opt("--evidence", "evidence", true, true),
            Opt("--close", "close", false, false),
        ];
        let p = parse(
            &w(&["task/1", "--evidence", "seen", "--close"]),
            &opts,
            false,
        )
        .unwrap();
        assert_eq!(
            (p.id.as_deref(), p.opts["evidence"].as_str()),
            (Some("task/1"), Some("seen"))
        );
        assert_eq!(
            parse(&w(&["task/1"]), &opts, false).err().unwrap(),
            "the following arguments are required: --evidence"
        );
        assert_eq!(
            parse(&w(&[]), &[], true).err().unwrap(),
            "the following arguments are required: id, text"
        );
        assert_eq!(
            parse(&w(&["task/1", "x"]), &[], false).err().unwrap(),
            "unrecognized arguments: x"
        );
    }

    /// What `sub`'s own parser reads, read off the parser's own table, as (switches, valued): leg_flags over TASK_FLAGS
    /// for the read legs and add (verbs.rs `cmd_task`), handoff.rs READS over TASK_FLAGS, places.rs NAMES, report.rs
    /// OPTS, and the fenced verbs' argparse table (verbs.rs `fenced_opts`, update.rs OPTS among them). No expectation
    /// here is copied by hand: a flag a parser gains is a flag these tests demand of the table and of the usage.
    fn parsed(sub: &str) -> (Vec<&'static str>, Vec<&'static str>) {
        let (mut switches, mut valued) = (Vec::new(), Vec::new());
        match sub {
            "show" | "list" | "history" | "priorities" | "add" | "handoff" | "health" | "burn" => {
                let reads: &[&str] = if sub == "handoff" { &crate::handoff::READS } else { crate::verbs::leg_flags(sub) };
                for Flag(flag, dest, arity) in &TASK_FLAGS {
                    if reads.contains(dest) {
                        if *arity == Arity::Switch { switches.push(*flag) } else { valued.push(*flag) }
                    }
                }
            }
            "place" => valued.extend(crate::places::NAMES.iter().map(|(flag, _)| *flag)),
            "report" => {
                for Opt(flag, _, takes, _) in &crate::report::OPTS {
                    if *takes { valued.push(*flag) } else { switches.push(*flag) }
                }
            }
            "claim" | "comment" | "close" | "observed" | "standdown" | "update" => {
                for Opt(flag, _, takes, _) in crate::verbs::fenced_opts(sub).0 {
                    if *takes { valued.push(*flag) } else { switches.push(*flag) }
                }
            }
            "reopen" => {
                for Opt(flag, _, takes, _) in crate::reopen::OPTS {
                    if *takes { valued.push(*flag) } else { switches.push(*flag) }
                }
            }
            _ => panic!("name the parser for fab task {sub} instead of assuming observed's flags"),
        }
        switches.sort_unstable();
        valued.sort_unstable();
        (switches, valued)
    }

    /// The page `fab task SUB --help` prints (verbs.rs `task_call`).
    fn help_page(sub: &str) -> &'static str {
        match sub {
            "standdown" => crate::verbs::standdown_usage(),
            "close" => crate::verbs::CLOSE_USAGE,
            _ => task_usage(),
        }
    }

    fn task_ops() -> impl Iterator<Item = &'static str> {
        crate::SERVED_OPS.into_iter().filter_map(|op| op.strip_prefix("task."))
    }

    /// The grammar of a help page: TASK_USAGE's lines before its closing prose paragraph.
    fn grammar(page: &str) -> &str {
        page.split("\nReads need").next().unwrap_or(page)
    }

    /// The clauses of `page` that spell `sub`: each grammar line, past "usage: fab task ", split at every `|` outside
    /// brackets, keeping the pieces whose first word is the verb (`place ID ... | place ID --release WHY` is two).
    fn clauses<'a>(page: &'a str, sub: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        for line in grammar(page).lines() {
            let line = line.trim_start();
            let line = line.strip_prefix("usage: fab task ").unwrap_or(line);
            let (mut depth, mut start) = (0i32, 0);
            let mut pieces = Vec::new();
            for (i, c) in line.char_indices() {
                match c {
                    '(' | '[' => depth += 1,
                    ')' | ']' => depth -= 1,
                    '|' if depth == 0 => {
                        pieces.push(&line[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            pieces.push(&line[start..]);
            out.extend(pieces.into_iter().map(str::trim).filter(|p| p.split_whitespace().next() == Some(sub)));
        }
        out
    }

    /// `flag` as a whole word of `text`: `--all` is not named by `--all-projects`.
    fn names(text: &str, flag: &str) -> bool {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).any(|word| word == flag)
    }

    #[test]
    fn a_clause_only_names_its_own_whole_flags() {
        let page = "usage: fab task list [--owner SEAT | --mine] [--all-projects] [--bad--json] | history ID [--json]";
        let list = clauses(page, "list");
        assert_eq!(list.len(), 1);
        assert!(names(list[0], "--mine"));
        assert!(!names(list[0], "--all"));
        assert!(!names(list[0], "--json"));
    }

    /// The parity teeth meta asked for: SUBVERB_FLAGS must hold exactly the flags the parser arms accept, read off the arms themselves.
    #[test]
    fn the_table_holds_every_flag_every_parser_arm_accepts() {
        // Walking only the table would silently stop checking any verb whose row went missing.
        let mut served: Vec<_> = task_ops().collect();
        let mut listed: Vec<_> = SUBVERB_FLAGS.iter().map(|(name, _)| *name).collect();
        served.sort_unstable();
        listed.sort_unstable();
        assert_eq!(listed, served, "SUBVERB_FLAGS must have one row per task.* op");
        for (sub, spec) in SUBVERB_FLAGS {
            let mut held = (spec.switches.to_vec(), spec.valued.to_vec());
            held.0.sort_unstable();
            held.1.sort_unstable();
            assert_eq!(held, parsed(sub), "SUBVERB_FLAGS[\"{sub}\"] and its parser arm disagree (switches, valued)");
        }
    }

    #[test]
    fn help_lists_every_flag() {
        let mut unsaid = Vec::new();
        for sub in task_ops() {
            let clauses = clauses(help_page(sub), sub);
            assert!(!clauses.is_empty(), "fab task {sub} --help prints no clause for {sub}");
            let (switches, valued) = parsed(sub);
            for flag in switches.iter().chain(&valued) {
                if !clauses.iter().any(|c| names(c, flag)) {
                    unsaid.push(format!("fab task {sub} {flag}"));
                }
            }
        }
        assert!(unsaid.is_empty(), "parsed but not in the verb's usage clause: {}", unsaid.join(", "));
        // `task mirror` is served through cli.run, past the task.* tables above (lib.rs), with its own page: every flag its
        // taker reads (taskmirror.rs FLAGS, --dry-run among them) is on that page too.
        for Flag(flag, _, _) in &crate::taskmirror::FLAGS {
            if !names(crate::taskmirror::USAGE, flag) {
                unsaid.push(format!("fab task mirror {flag}"));
            }
        }
        assert!(unsaid.is_empty(), "parsed but not on fab task mirror's page: {}", unsaid.join(", "));
        // place's own refusal page (places.rs usage) is the task page's place clause, word for word.
        assert!(task_usage().contains(crate::places::usage().trim_start_matches("usage: fab task ")), "places::usage drifted from the task page");
    }

    /// The regression itself, from the other side: every flag the parser arms accept must pass the guard, a foreign leg
    /// flag must pass the guard and be refused by the leg ("is not read by this verb"), and a flag no arm holds must
    /// still be refused. The guard runs before the parser, so a table gap turns an accepted call into exit 2 — `fab
    /// task priorities --mine` did exactly that.
    #[test]
    fn the_guard_answers_every_flag_the_arms_accept() {
        for (sub, _) in SUBVERB_FLAGS {
            let (switches, valued) = parsed(sub);
            for flag in switches.iter().chain(&valued) {
                let mut words = vec![(*sub).to_string()];
                words.push(flag.to_string());
                if valued.contains(flag) {
                    words.push("v".to_string()); // a valued flag needs its value before the next word is read
                }
                assert_eq!(
                    unknown_flag(&words),
                    None,
                    "the guard refuses `{flag}` for `{sub}`, but a parser arm accepts it: the table does not hold it"
                );
            }
        }
        // A flag no arm holds still refuses, in the verb's own words.
        assert!(unknown_flag(&w(&["priorities", "--minee"]))
            .unwrap()
            .starts_with("unknown flag --minee for 'fab task priorities'; did you mean: --mine"));
    }

    #[test]
    fn a_foreign_leg_flag_passes_the_guard_and_the_leg_names_it() {
        assert_eq!(unknown_flag(&w(&["priorities", "--evidence"])), None);
        assert_eq!(unknown_flag(&w(&["show", "task/1", "--because", "x"])), None);
        assert_eq!(unknown_flag(&w(&["show", "task/1", "--mine"])), None);
        // The pool is checked over every long flag, so a leg flag before an unnamed one does not hide it.
        assert!(unknown_flag(&w(&["show", "task/1", "--mine", "--sha", "x"]))
            .unwrap()
            .starts_with("unknown flag --sha for 'fab task show'"));
        // A flag named nowhere refuses even beside a leg flag the subverb reads.
        assert!(unknown_flag(&w(&["priorities", "--all", "--frobnicate"]))
            .unwrap()
            .starts_with("unknown flag --frobnicate for 'fab task priorities'"));
    }

    #[test]
    fn close_words_handles_leading_flags_and_dash_notes() {
        let (close_opts, close_text) = crate::verbs::fenced_opts("close");
        let check = |args: &[&str], want_id: &str, want_text: &[&str]| {
            let out = close_words(&w(args)).unwrap_or_else(|| panic!("expected Some for {args:?}"));
            let mut guard_words = vec!["close".to_owned()];
            guard_words.extend(out.iter().cloned());
            assert_eq!(unknown_flag(&guard_words), None, "guard refused {out:?} from {args:?}");
            let parsed = parse(&out, close_opts, close_text)
                .unwrap_or_else(|e| panic!("parse failed for {out:?} from {args:?}: {e}"));
            assert_eq!(parsed.id.as_deref(), Some(want_id), "{args:?} -> {out:?}");
            let got: Vec<&str> = parsed.text.iter().map(String::as_str).collect();
            assert_eq!(got, want_text, "{args:?} -> {out:?}");
        };

        // 1. Flags before the task ID must not cause close_words to reject --sha.
        check(
            &["--repo", "/tmp/r", "task/1", "--sha", "abcdef1234567", "--note", "SEEN: it"],
            "task/1",
            &["abcdef1234567", "SEEN: it"],
        );
        check(
            &["--open-children-stay", "task/1", "--sha", "abcdef1234567", "--note", "SEEN: it"],
            "task/1",
            &["abcdef1234567", "SEEN: it"],
        );

        // 2. Dash-prefixed notes (bullets or flag prose) must stay positional text, not become unknown flags.
        check(
            &["task/1", "--sha", "abcdef1234567", "--note", "- bullet; SEEN: it", "--repo", "/tmp/r"],
            "task/1",
            &["abcdef1234567", "- bullet; SEEN: it"],
        );
        check(
            &["task/1", "--sha", "abcdef1234567", "--note", "--after fixed; SEEN: it"],
            "task/1",
            &["abcdef1234567", "--after fixed; SEEN: it"],
        );

        // 3. A valued close flag's value that happens to spell --ref/--note is not reparsed.
        assert_eq!(
            close_words(&w(&["task/1", "--learned", "--ref", "abcdef1234567", "SEEN: it"])),
            Some(w(&["task/1", "--learned", "--ref", "abcdef1234567", "SEEN: it"]))
        );

        // 4. Missing task ID or missing --note value before another flag still refuses.
        assert_eq!(close_words(&w(&["--sha", "abcdef1234567"])), None);
        assert_eq!(close_words(&w(&["task/1", "--note", "--sha", "abcdef1234567"])), None);
    }
}
