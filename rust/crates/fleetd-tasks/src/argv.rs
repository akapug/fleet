//! The words a task op carries, read as gen3 reads them: the help ask (fleetd/helpask.py), the unknown-flag guard derived
//! from the verb's usage (fleetd/ownerops.py unknown_flag over fleetd/argv.py), `fab task`'s flag taker
//! (fleetd/follow.py `_take`) and the argparse shape of the custody-fenced verbs (fleetd/taskverbs.py `parsed`).
//! The flag check itself is the base crate's (fleetd_infra::argv::unknown_flag); this reader names `fab task`'s flags.

use serde_json::{Map, Value};

/// gen3 fleetd/follow.py TASK_USAGE, word for word (the client keeps its own copy equal to it).
pub const TASK_USAGE: &str = "usage: fab task show ID [--json] [--ledger native|union] | list [--all] [--all-projects] [--owner SEAT | --mine] [--json] [--evidence] | history ID | priorities [--all] [--json] | handoff ID SEAT [--because TEXT] | claim ID [--because TEXT] [--force --reason TEXT [--apply]] | add TITLE... --act TEXT (--due WHEN | --recheck DUR) [--owner SEAT|UNOWNED] [--priority P0-P3] [--title TEXT] [--criterion TEXT]... [--ref REF]... [--affects SEAT]... [--go-live-down TEXT] | comment ID TEXT... | close ID [--open-children-stay] REASON... | observed ID --evidence TEXT [--close] | update ID (--priority P0-P3 | --project NAME --because TEXT | --due WHEN --because TEXT | --recheck DUR --because TEXT | --add-label LABEL... | --remove-label LABEL...)\n       `observed` RECORDS what was seen and leaves the row OPEN; `close`, or `observed --close`, ENDS it.\n       --affects SEAT STOPS that seat: its process rests until the row's go-live step is recorded. It needs --go-live-down TEXT (what that step does that needs the seat down) and an author who is the owner, the seat itself or its lead, and never names a lead. A row that only concerns a seat mentions it in chat instead.\n       A close or observation that cites a commit is accepted when every sha it names is a commit on the trunk, and, when the row names a path, the commit touches it; a citation that does not verify is refused with the reason.\n       Clock updates require the row owner, project lead or configured integrator; each extension is at most task.due_move_max_h hours.\n       report --producer --cause REF --event-id ID --priority P0-P3 --project NAME [--note TEXT] [--ref REF] [--kind KIND] [--owner SEAT] [--act TEXT (--due WHEN | --recheck DUR)] -- TITLE...\n       place ID (--on SEAT | --move-to SEAT | --hold WHY) --role ROLE --brief REV [--why TEXT] | place ID --release WHY\n       A report creating new work requires --act and a due/recheck clock; counting an open cause keeps its act, owner and clock.\nReads need 3's goal and task record, the same one `fab goal` and `fleet step` write; ID is task/N, goal/N, a project's id (fleet/446), or N or #N, which names only your own project's record and refuses otherwise. A task enters the record with `fab task add TITLE --act TEXT --due WHEN` (which mints the next task/N) or `fleet step task/N --act TEXT --due WHEN` on an id you hold; handoff names its new owner seat. `handoff ID [ID...] SEAT` hands every named row to that seat under one ledger read, and sends one notice per previous holder, naming every row it gave up. `fab task claim ID` is the one door a seat takes a row through: it writes `claimed:<seat>` and refuses a row another seat already holds, naming the holder.";

/// The flags TASK_USAGE names alone, and those it names with a value after them (gen3 ownerops `_USAGE_FLAG`).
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
const VALUED: [&str; 29] = [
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
];

pub use fleetd_infra::argv::asks_help;

/// The flags one verb reads (gen3 ownerops `unknown_flag`, derived from the verb's usage): alone, with a value after
/// them, and those that take every word after them (gen3 REST_FLAGS).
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

/// Per-subverb flag pools for `fab task` (gen3 ownerops `UNSAID_FLAGS`' shape: what the verb reads beyond what TASK_USAGE
/// says). Each pool is the subverb's OWN flags — the clauses of TASK_USAGE it may use, plus the ones its own parser reads
/// (fenced's Opt tables for claim/comment/close/observed, leg_flags for show/list/add/priorities/history, update.rs's
/// OPTS, report.rs's OPTS, places.rs's names, handoff.rs's one flag). `unknown_flag` narrows the hint and the
/// no-near fallback to these; an unnamed subverb falls back to TASK_SPEC (the whole pool, the old behaviour).
pub const SUBVERB_FLAGS: &[(&str, FlagSpec)] = &[
    ("show", FlagSpec { switches: &["--json"], valued: &["--ledger", "--project"], rest: &[] }),
    ("list", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--json", "--evidence"], valued: &["--owner", "--project"], rest: &[] }),
    ("history", FlagSpec { switches: &["--json"], valued: &[], rest: &[] }),
    ("priorities", FlagSpec { switches: &["--all", "--all-projects", "--mine", "--json"], valued: &["--owner", "--project"], rest: &[] }),
    ("handoff", FlagSpec { switches: &[], valued: &["--because"], rest: &[] }),
    ("claim", FlagSpec { switches: &["--force", "--apply"], valued: &["--because", "--reason"], rest: &[] }),
    ("add", FlagSpec {
        switches: &[],
        valued: &["--act", "--due", "--recheck", "--owner", "--priority", "--title", "--criterion", "--ref", "--affects", "--go-live-down", "--project"],
        rest: &[],
    }),
    ("comment", FlagSpec { switches: &[], valued: &[], rest: &[] }),
    ("close", FlagSpec { switches: &["--open-children-stay"], valued: &["--repo"], rest: &[] }),
    ("observed", FlagSpec { switches: &["--close", "--open-children-stay"], valued: &["--evidence", "--repo"], rest: &[] }),
    ("update", FlagSpec { switches: &[], valued: &["--priority", "--project", "--due", "--recheck", "--add-label", "--remove-label", "--because"], rest: &[] }),
    ("standdown", FlagSpec { switches: &[], valued: &["--until"], rest: &[] }),
    ("report", FlagSpec {
        switches: &["--producer"],
        valued: &["--cause", "--event-id", "--priority", "--project", "--note", "--kind", "--owner", "--act", "--due", "--recheck", "--ref"],
        rest: &[],
    }),
    ("place", FlagSpec {
        switches: &[],
        valued: &["--on", "--move-to", "--hold", "--role", "--brief", "--release", "--why"],
        rest: &[],
    }),
];

/// The refusal of the first flag `fab task <subverb>` does not read, before anything runs; None when every flag
/// either the subverb reads or another leg reads. gen3 has two tiers and gen5 keeps both (fleetd/argv.py:26-56,
/// fleetd/follow.py:4508-4517):
///
/// 1. gen3's guard walks the WHOLE `fab task` pool — TASK_USAGE is "THE GUARD'S REGISTRY, AND IT IS PER VERB, NOT
///    PER SUBVERB" (follow.py:4508-4513) — so a flag named on another leg PASSES the guard and the leg that does not
///    read it refuses it: "fab task priorities: --evidence is not read by this verb" + the usage text. gen5 keeps that
///    split: a flag TASK_USAGE names passes here, and the leg (cmd_task's leg_flags, handoff's foreign check, fenced's
///    parser) refuses it with those words before it acts.
/// 2. A flag TASK_USAGE names nowhere would exit 0 having ignored it — the silent-ignore defect the guard exists to
///    stop — so the guard refuses it, and the hint and the no-near fallback print the subverb's OWN flags, never the
///    whole pool: a hint that names a flag the verb refuses sends the agent in a circle (`fab task close task/N
///    --sha X` once answered "did you mean: --why", and --why is then refused as unknown too, because close's own
///    parser reads only --open-children-stay and --repo) — meta 12-15 04:08Z, chat 5b4d31b3f056.
///
/// The walk is gen3's (fleetd/argv.py:26-56): a valued flag takes the next word as its value, a bare `--` stops the
/// walk, and the `=` form of a flag the verb reads is refused with its named form. A flag the subverb's own table
/// holds but TASK_USAGE does not (standdown's --until) passes too: verbs.rs:210 lets standdown past the guard, so
/// this walk is the only place it could be refused.
///
/// NNUTS: the mechanism that did this job before is gen3 ownerops.py:60-71 `unknown_flag(verb, args)` (whole-TASK_USAGE
/// pool for `fab task`, ownerops.py:614; per-verb pools for the owner verbs). Tier 2's narrowing is the improvement
/// meta asked for on top of the restoration; `TASK_SPEC` stays the fallback for a subverb the table does not know.
pub fn unknown_flag(args: &[String]) -> Option<String> {
    let sub = args.first().map(String::as_str);
    let spec = sub
        .and_then(|sub| SUBVERB_FLAGS.iter().find(|(name, _)| *name == sub).map(|(_, spec)| spec))
        .unwrap_or(&TASK_SPEC);
    let prog = match sub {
        Some(sub) => format!("fab task {sub}"),
        None => "fab task".to_owned(),
    };
    // gen3 fleetd/argv.py:26-56: args[0] is the subverb, the walk reads the rest; a valued flag takes the next word
    // as its value, a bare `--` stops the walk, and the `=` form of a flag the verb reads is refused with its named
    // form. A flag in the pool OR the subverb's own table passes: the pool flags are refused by the leg that does not
    // read them ("is not read by this verb"), the table's by the parser arm that reads them.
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
            // gen3 argv.py:38-41: the `=` form of a flag the verb reads is refused, "write it `X VALUE`".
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
                return Some(format!("unknown flag {word} for '{prog}'; {said}"));
            }
            // gen3 argv.py:28-30: a valued flag takes the next word as its value, so the walk steps over it.
            if VALUED.contains(&name.as_str()) || spec.valued.contains(&name.as_str()) {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    // Every flag is named in TASK_USAGE or the subverb's own table: the leg refuses the foreign ones
    // (gen3 follow.py:4508-4517).
    None
}

/// gen3 ownerops `unknown_flag` over argv `unknown_flag` and `unknown_flag_refusal` (fleetd_infra::argv): the refusal of the
/// first long flag, before a bare `--` or a rest flag, that `verb`'s subverb does not read. `text_at` names, per subverb,
/// how many positionals come before its text: there a flag-shaped word is text unless it nearly spells a real flag.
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

/// gen3 fleetd/argv.py suggest: the nearest known word as a hint (difflib's default cutoff, 0.6), or "".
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

/// gen3 TASK_FLAGS.
pub const TASK_FLAGS: [Flag; 21] = [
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
];

/// gen3 `_take`: the flags' fields and the words left. A valued flag at the end is "wants a value".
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

/// gen3 taskverbs `parsed`'s argparse: `id`, then `text` (nargs +) when `text` is asked, with `opts` anywhere.
/// The error words are argparse's own.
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
    let (got, mut positional, mut unknown) = scan(args, opts, appends, refused)?;
    let mut missing: Vec<&str> = Vec::new();
    let id = (!positional.is_empty()).then(|| positional.remove(0));
    if id.is_none() {
        missing.push("id");
    }
    let words = if text {
        std::mem::take(&mut positional)
    } else {
        Vec::new()
    };
    if text && words.is_empty() {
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

/// gen3 taskverbs `parsed`'s report arm: `opts` (the dests in `appends` gathered into a list, argparse's
/// `action="append"`), then `title` (nargs +), added last, so argparse names it last among the missing.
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
    fn the_guard_reads_the_usage_as_gen3_does() {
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

    /// The parity teeth meta asked for (12-16, the priorities regression): SUBVERB_FLAGS must hold every flag
    /// the parser arms accept. Each expectation is copied from the arm that parses the subverb — leg_flags
    /// (verbs.rs) for the read verbs, the fenced Opt match (verbs.rs) for the write verbs, update.rs OPTS,
    /// report.rs OPTS, places.rs `names`, handoff.rs's because-only rule — so the table is written against
    /// the same source of truth the parser is. A flag a parser accepts that the table does not hold makes the
    /// guard refuse a call gen3 answers, which is exactly what `priorities --mine` did (e8860f634a).
    /// The `==` comparison fails both ways: an accepted flag the table drops AND a held flag the parser
    /// dropped (the table would then hint a flag the verb refuses).
    fn table_parity(sub: &str, switches: &[&str], valued: &[&str]) {
        let spec = SUBVERB_FLAGS
            .iter()
            .find(|(name, _)| *name == sub)
            .map(|(_, spec)| spec)
            .unwrap_or_else(|| panic!("SUBVERB_FLAGS has no {sub} row"));
        let mut expected: Vec<&str> = switches.to_vec();
        expected.extend_from_slice(valued);
        expected.sort_unstable();
        let mut held: Vec<&str> = spec.switches.to_vec();
        held.extend_from_slice(spec.valued);
        held.sort_unstable();
        assert_eq!(
            held, expected,
            "SUBVERB_FLAGS[\"{sub}\"] and its parser arm disagree: the table must hold exactly the flags the parser accepts"
        );
    }

    #[test]
    fn the_table_holds_every_flag_every_parser_arm_accepts() {
        // leg_flags (verbs.rs): the read verbs' taker pool, the source of truth cmd_task checks foreign flags against.
        table_parity("show", &["--json"], &["--ledger", "--project"]);
        table_parity(
            "list",
            &["--all", "--all-projects", "--mine", "--json", "--evidence"],
            &["--owner", "--project"],
        );
        table_parity("history", &["--json"], &[]);
        table_parity("priorities", &["--all", "--all-projects", "--mine", "--json"], &["--owner", "--project"]);
        // The fenced Opt match (verbs.rs) and the dedicated parsers behind it.
        table_parity("handoff", &[], &["--because"]); // handoff.rs: TASK_FLAGS then refuses every field but because
        table_parity("claim", &["--force", "--apply"], &["--because", "--reason"]);
        table_parity("comment", &[], &[]);
        table_parity("close", &["--open-children-stay"], &["--repo"]);
        table_parity("observed", &["--close", "--open-children-stay"], &["--evidence", "--repo"]); // the fenced `_` default arm
        table_parity("update", &[], &["--priority", "--project", "--due", "--recheck", "--add-label", "--remove-label", "--because"]); // update.rs OPTS
        table_parity("standdown", &[], &["--until"]);
        table_parity(
            "report",
            &["--producer"],
            &["--cause", "--event-id", "--priority", "--project", "--note", "--kind", "--owner", "--act", "--due", "--recheck", "--ref"],
        ); // report.rs OPTS
        table_parity(
            "place",
            &[],
            &["--on", "--move-to", "--hold", "--release", "--role", "--brief", "--why"],
        ); // places.rs `names`
    }

    /// The regression itself, from the other side: every flag the parser arms accept must pass the guard,
    /// a foreign leg flag must pass the guard and be refused by the leg ("is not read by this verb"),
    /// and a flag no arm holds must still be refused. The guard runs before the parser, so a table gap turns
    /// an accepted call into exit 2 — `fab task priorities --mine` did exactly that (meta 12-16 05:10Z).
    #[test]
    fn the_guard_answers_every_flag_the_arms_accept() {
        let accepted: &[(&str, &[&str])] = &[
            ("show", &["--json", "--ledger", "--project"]),
            ("list", &["--all", "--all-projects", "--mine", "--json", "--evidence", "--owner", "--project"]),
            ("history", &["--json"]),
            ("priorities", &["--all", "--all-projects", "--mine", "--json", "--owner", "--project"]),
            ("handoff", &["--because"]),
            ("claim", &["--force", "--apply", "--because", "--reason"]),
            ("comment", &[]),
            ("close", &["--open-children-stay", "--repo"]),
            ("observed", &["--close", "--open-children-stay", "--evidence", "--repo"]),
            ("update", &["--priority", "--project", "--due", "--recheck", "--add-label", "--remove-label", "--because"]),
            ("standdown", &["--until"]),
            (
                "report",
                &[
                    "--producer", "--cause", "--event-id", "--priority", "--project", "--note", "--kind", "--owner",
                    "--act", "--due", "--recheck", "--ref",
                ],
            ),
            ("place", &["--on", "--move-to", "--hold", "--release", "--role", "--brief", "--why"]),
        ];
        for (sub, flags) in accepted {
            let valued = SUBVERB_FLAGS
                .iter()
                .find(|(name, _)| *name == *sub)
                .map(|(_, spec)| spec.valued)
                .unwrap_or(&[][..]);
            for flag in *flags {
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
        // A flag no arm holds still refuses, in the verb's own words (the narrowed pool: meta 12-15 04:08Z).
        assert!(unknown_flag(&w(&["priorities", "--minee"]))
            .unwrap()
            .starts_with("unknown flag --minee for 'fab task priorities'; did you mean: --mine"));
    }

    /// gen3 ownerops.py:614 guards over the WHOLE TASK_USAGE pool before cmd_task, so a flag another leg reads
    /// passes the guard and the leg refuses it: "fab task priorities: --evidence is not read by this verb\n{TASK_USAGE}"
    /// (follow.py:4514-4517). A guard that refused it first with its own words would answer the red fixture's one
    /// remaining call differently from gen3 (the priorities parity test, blackbox 08).
    #[test]
    fn a_foreign_leg_flag_passes_the_guard_and_the_leg_names_it() {
        // priorities reads no --evidence (leg_flags, verbs.rs); list does. gen3 answers the same call the same way.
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
