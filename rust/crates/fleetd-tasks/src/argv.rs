
use serde_json::{Map, Value};

pub const TASK_USAGE: &str = "usage: fab task show ID [--json] [--ledger native|union] [--project NAME] | list [--all] [--all-projects] [--owner SEAT | --mine] [--project NAME] [--json] [--evidence] | history ID [--json] | priorities [--all] [--all-projects] [--owner SEAT | --mine] [--project NAME] [--json] | handoff ID SEAT [--because TEXT] [--project NAME] | claim ID [--because TEXT] [--force --reason TEXT [--apply]] | add TITLE... --act TEXT (--due WHEN | --recheck DUR) [--owner SEAT|UNOWNED] [--priority P0-P3] [--title TEXT] [--criterion TEXT]... [--ref REF]... [--affects SEAT]... [--go-live-down TEXT] [--project NAME] [--intent probe|scale] [--waits-for TEXT] [--after task/N|live:SHA|at:STAMP]... [--do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT] [--look 'KIND ARG' --look-must 'PHRASE'] | comment ID [--stdin] [--project NAME] TEXT... | close ID [--open-children-stay] [--repo PATH] [--because TEXT] [--cause WORD] [--learned TEXT] [--ended DATE] REASON... | reopen ID [--because TEXT] | observed ID --evidence TEXT [--close [--cause WORD]] [--open-children-stay] [--repo PATH] [--learned TEXT] [--ended DATE] | update ID (--priority P0-P3 | --project NAME --because TEXT | --due WHEN --because TEXT [--waits-for TEXT] | --recheck DUR --because TEXT | --add-label LABEL... | --remove-label LABEL... | --ref PATH [--ref PATH]... --because TEXT | --criterion TEXT [--criterion TEXT]... [--ref PATH]... --because TEXT | --intent probe|scale --because TEXT | --after task/N|live:SHA|at:STAMP|none [--after ...] | --do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT [--asked-before \"<what is different this time>\"] | --look 'KIND ARG' --look-must 'PHRASE' --because TEXT)
       `observed` RECORDS what was seen and leaves the row OPEN; `close`, or `observed --close`, ENDS it.
       --affects SEAT STOPS that seat: its process rests until the row's go-live step is recorded. It needs --go-live-down TEXT (what that step does that needs the seat down) and an author who is the owner, the seat itself or its lead, and never names a lead. A row that only concerns a seat mentions it in chat instead.
       A close or observation that cites a commit is accepted when every sha it names is a commit on the trunk, and, when the row names a path, the commit touches it; a citation that does not verify is refused with the reason.
       A row met by a chat row, with no commit, closes with `close ID 'met-by chat:ROW CRITERION...'`: the row is posted and later than the task, each criterion is quoted word for word, and the project's lead confirms it. A row no longer needed is not closed as done: `fleet step ID --abandon WHY` ends it, by the row's owner seat, its project's lead or the configured integrator; the owner alone ends his own ask.
       Clock updates require the row owner, project lead or configured integrator; each extension is at most task.due_move_max_h hours.
       A --due further out than its priority's tasks.due_max_h stands only with --waits-for TEXT naming what it waits for (a reset, a release, a person, a count of days, another row); without one it is brought to the priority's limit and one line says so. The reason rides on the row and `fab task show` shows it.
       `update --ref PATH --because TEXT` corrects the repo-relative path the row named: the row's owner, its project's lead or the configured integrator may do it, the row's own refs take the new path, and the record's history keeps the old one beside the new with the reason. A close after it proves its commit against the corrected path. `update --intent probe|scale --because TEXT` corrects what the row states it is, by the same three: probe = local, never ships (the land door refuses its tips); a row that still says work is read as probe; scale = meant to ship. `update --criterion TEXT [--ref PATH] --because TEXT`, by the same three, adds what done is to a row filed without it; a criterion already there is never replaced.
       report --producer --cause REF --event-id ID --priority P0-P3 --project NAME [--note TEXT] [--ref REF] [--kind KIND] [--owner SEAT] [--act TEXT (--due WHEN | --recheck DUR)] [--intent probe|scale] -- TITLE...
       place ID (--on SEAT | --move-to SEAT | --hold WHY [--wait-for SEAT]) --role ROLE --brief REV [--why TEXT] | place ID --release WHY | health [--project NAME | --all-projects] [--json] | burn [--since NNs|NNm|NNh|NNd] [--project NAME] [--json]
       A report creating new work requires --act and a due/recheck clock; counting an open cause keeps its act, owner and clock.
Reads need 3's goal and task record, the same one `fab goal` and `fleet step` write; ID is task/N, goal/N, a project's id (fleet/446), or N or #N, which names only your own project's record and refuses otherwise. A task enters the record with `fab task add TITLE --act TEXT --due WHEN` (which mints the next task/N) or `fleet step task/N --act TEXT --due WHEN` on an id you hold; handoff names its new owner seat. `handoff ID [ID...] SEAT` hands every named row to that seat under one ledger read, and sends one notice per previous holder, naming every row it gave up. `fab task claim ID` is the one door a seat takes a row through: it writes `claimed:<seat>` and refuses a row another seat already holds, naming the holder.";

const SWITCHES: [&str; 11] = [
    "--all",
    "--all-projects",
    "--apply",
    "--close",
    "--force",
    "--json",
    "--mine",
    "--open-children-stay",
    "--producer",
    "-h",
    "--help",
];
const VALUED: [&str; 39] = [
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
    ("show", FlagSpec { switches: &["--json"], valued: &["--ledger", "--project"], rest: &[] }),
    ("list", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--json", "--evidence"], valued: &["--owner", "--project"], rest: &[] }),
    ("history", FlagSpec { switches: &["--json"], valued: &[], rest: &[] }),
    ("priorities", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--json"], valued: &["--owner", "--project"], rest: &[] }),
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
    ("update", FlagSpec { switches: &[], valued: &["--priority", "--project", "--due", "--recheck", "--add-label", "--remove-label", "--because", "--ref", "--criterion", "--intent", "--waits-for", "--after", "--do", "--where", "--takes", "--if-not", "--tried", "--asked-before", "--look", "--look-must"], rest: &[] }),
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
                return Some(format!("unknown flag {word} for '{prog}'; {said}{way}"));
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

pub const TASK_FLAGS: [Flag; 32] = [
    Flag("--json", "json", Arity::Switch),
    Flag("--all", "all", Arity::Switch),
    Flag("--owner", "owner", Arity::Value),
    Flag("--mine", "mine", Arity::Switch),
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
    finish_parse(got, id, words, &missing, &unknown)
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
            "standdown" => crate::verbs::STANDDOWN_USAGE,
            "close" => crate::verbs::CLOSE_USAGE,
            _ => TASK_USAGE,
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
        // place's own refusal page (places.rs USAGE) is the clause TASK_USAGE prints for it, word for word.
        assert!(TASK_USAGE.contains(crate::places::USAGE.trim_start_matches("usage: fab task ")), "places::USAGE drifted from TASK_USAGE");
    }

    /// The Go string literals of one source line, unescaped (\n, \t, \", \\).
    fn go_literals(line: &str) -> Vec<String> {
        let (mut out, mut cur, mut inside, mut esc) = (Vec::new(), String::new(), false, false);
        for c in line.chars() {
            match (inside, esc, c) {
                (false, _, '"') => inside = true,
                (false, _, _) => {}
                (true, true, c) => {
                    cur.push(match c { 'n' => '\n', 't' => '\t', c => c });
                    esc = false;
                }
                (true, false, '\\') => esc = true,
                (true, false, '"') => {
                    out.push(std::mem::take(&mut cur));
                    inside = false;
                }
                (true, false, c) => cur.push(c),
            }
        }
        out
    }

    /// The line the shipped client holds that starts with `prefix` in `file`: the last go/kept-client patch (applied in
    /// name order, as scripts/build-kept-fleet applies them) that writes such a line, else the vendored go/client's.
    fn client_line(file: &str, prefix: &str) -> String {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../go");
        let mut patches: Vec<_> = std::fs::read_dir(root.join("kept-client"))
            .expect("go/kept-client reads")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "patch"))
            .collect();
        patches.sort();
        let mut found = None;
        for p in &patches {
            let text = std::fs::read_to_string(p).expect("patch reads");
            if let Some(line) = text.lines().filter_map(|l| l.strip_prefix('+')).rfind(|l| l.trim_start().starts_with(prefix)) {
                found = Some(line.to_owned());
            }
        }
        found.unwrap_or_else(|| {
            let text = std::fs::read_to_string(root.join("client").join(file)).expect("vendored client reads");
            text.lines().find(|l| l.trim_start().starts_with(prefix)).unwrap_or_else(|| panic!("{file} holds no {prefix}")).to_owned()
        })
    }

    #[test]
    fn the_client_page_is_this_page() {
        let read = client_line("cmd/fabc/reads.go", "return \"Create a task: \"");
        let page = go_literals(&read).into_iter().find(|l| l.contains("usage: fab task")).expect("readUsage(\"task\") names the usage");
        assert_eq!(page, format!(".\n{}\n", grammar(TASK_USAGE)), "fabc readUsage(\"task\") is not TASK_USAGE: add a go/kept-client patch that makes it so");
        let standdown = client_line("cmd/fleet/commandusage.go", "usage = \"usage: fab task standdown");
        assert_eq!(go_literals(&standdown).concat(), crate::verbs::STANDDOWN_USAGE, "the client's standdown page drifted");
        let place = client_line("cmd/fleet/commandusage.go", "usage = \"usage: fab task place");
        assert_eq!(go_literals(&place).concat().lines().next(), Some(crate::places::USAGE), "the client's place page drifted");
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
}
