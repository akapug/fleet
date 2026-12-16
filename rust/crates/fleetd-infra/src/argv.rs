//! Lex already-split arguments using a verb's own grammar. No shell splitting,
//! global flags, inherited help, value conversion, or command execution.
//!
//! Gen3 `b0f0e5a84707` did not have one grammar. `client/cmd/fleet/landcustody.go:59`
//! uses Go FlagSet (single/double-dash, split/equals values, stop at a positional,
//! then rejects remaining args). `client/cmd/fleet/fabroute.go:138` only projects
//! the first `--repo` before `--`; a trailing bare `--repo` falls back to `.`.
//! `client/cmd/fabc/gateread.go:794` removes flags in caller-selected order, not
//! argv order. Neither that removal order nor the router's fallback is implied
//! by this walker. In particular, it never searches for flags inside known
//! values. Contextual cases such as chat read's optional DM seat
//! (`client/cmd/fleet/main.go:1467`) need a separate caller decision.

pub mod flag;

pub use flag::{close_match, guard_tail, suggest, unknown_flag};

/// gen3 `helpask.asks_help` (fleetd/helpask.py): a help word (`--help`, `-h`) before any `--` asks for usage, wherever
/// it stands. The one reading every verb and the words router share.
pub fn asks_help<S: AsRef<str>>(words: &[S]) -> bool {
    words.iter().map(AsRef::as_ref).take_while(|w| *w != "--").any(|w| w == "--help" || w == "-h")
}

/// Why gen3's verb parse (fleetd/seats/verbs.py `parse`) stopped. `Usage` is its error (a help word, a valued flag with no
/// value or given twice), which the verb answers with its usage, and cli.run turns into help when a help word asked;
/// `NotServed` is its NotMoved, an unknown `--flag` (`<flag> is not served here`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerbStop {
    Usage(String),
    NotServed(String),
}

/// The flags gen3's verb parse saw: each with its value, `None` for a switch.
pub type VerbFlags = std::collections::BTreeMap<String, Option<String>>;

/// A verb's words as gen3's `parse(args, valued, flags)` reads them: the positionals in order, and each flag seen, with its
/// value (`None` for a switch). A help word stops the parse before anything acts; a valued flag wants one value, once; any
/// other `--word` stops it as not served, unless a help word follows it.
pub fn verb_parse<S: AsRef<str>>(
    args: &[S],
    valued: &[&str],
    flags: &[&str],
) -> Result<(Vec<String>, VerbFlags), VerbStop> {
    let is_help = |w: &str| w == "--help" || w == "-h";
    let (mut out, mut seen, mut i) = (Vec::new(), std::collections::BTreeMap::new(), 0);
    while i < args.len() {
        let word = args[i].as_ref();
        if is_help(word) {
            return Err(VerbStop::Usage(format!("{word} asks for usage")));
        }
        if valued.contains(&word) {
            if i + 1 >= args.len() || seen.contains_key(word) {
                return Err(VerbStop::Usage(format!("{word} wants one value")));
            }
            seen.insert(word.to_owned(), Some(args[i + 1].as_ref().to_owned()));
            i += 2;
        } else if flags.contains(&word) {
            seen.insert(word.to_owned(), None);
            i += 1;
        } else if word.starts_with("--") {
            if asks_help(&args[i..]) {
                let help = args[i + 1..].iter().map(AsRef::as_ref).find(|w| is_help(w)).unwrap_or(word);
                return Err(VerbStop::Usage(format!("{help} asks for usage")));
            }
            return Err(VerbStop::NotServed(word.to_owned()));
        } else {
            out.push(word.to_owned());
            i += 1;
        }
    }
    Ok((out, seen))
}

use std::collections::HashMap;
use std::fmt;

/// `Any` consumes even a flag-looking token or `--` as the required value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NextValue {
    Any,
    NonOption,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueForm {
    Next(NextValue),
    Inline,
    Either(NextValue),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arity {
    Switch,
    /// A bare switch or an explicit `=VALUE`; never takes the next token.
    OptionalInline,
    Value(ValueForm),
}

/// Occurrence policy is shared by all spellings of the same flag. First and
/// Last select an effective occurrence but still validate every occurrence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Repeat {
    Reject,
    First,
    Last,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlagSpec<'a> {
    /// Canonical spelling, including its dash prefix.
    pub name: &'a str,
    pub aliases: &'a [&'a str],
    pub arity: Arity,
    pub repeat: Repeat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Positionals {
    Reject,
    Intermixed,
    StopAtFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnknownOption {
    Reject,
    /// Retain an unknown flag-shaped token in `remaining` without consuming a value.
    Keep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Terminator {
    /// Bare `--` is an unknown option, not a delimiter.
    None,
    /// Consume a bare `--` encountered while parsing options; tail tokens are data.
    DoubleDash,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Grammar<'a> {
    pub flags: &'a [FlagSpec<'a>],
    pub positionals: Positionals,
    pub unknown: UnknownOption,
    pub terminator: Terminator,
}

/// An owned token or inline value. Indices refer to the input slice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Token {
    pub index: usize,
    pub text: String,
}

/// Evidence of an option occurrence, not of a string that merely looks like
/// an option. An inline value has the same index as the spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mode {
    pub name: String,
    pub spelling: Token,
    pub value: Option<Token>,
    pub effective: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Parsed {
    /// All validated occurrences in argv order, including superseded ones.
    pub modes: Vec<Mode>,
    /// Positionals and any explicitly kept unknown options in argv order.
    pub remaining: Vec<Token>,
    pub terminator_index: Option<usize>,
}

impl Parsed {
    pub fn effective<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Mode> + 'a {
        self.modes
            .iter()
            .filter(move |mode| mode.effective && mode.name == name)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidSpelling(String),
    AmbiguousSpelling(String),
    UnknownOption(Token),
    UnexpectedPositional(Token),
    MissingValue(Token),
    UnexpectedValue(Token),
    RepeatedOption { option: Token, first_index: usize },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpelling(s) => write!(f, "invalid option spelling {s:?}"),
            Self::AmbiguousSpelling(s) => write!(f, "ambiguous option spelling {s:?}"),
            Self::UnknownOption(t) => write!(f, "argv[{}]: unknown option {:?}", t.index, t.text),
            Self::UnexpectedPositional(t) => {
                write!(f, "argv[{}]: unexpected argument {:?}", t.index, t.text)
            }
            Self::MissingValue(t) => write!(f, "argv[{}]: {} needs a value", t.index, t.text),
            Self::UnexpectedValue(t) => {
                write!(
                    f,
                    "argv[{}]: {} does not take an inline value",
                    t.index, t.text
                )
            }
            Self::RepeatedOption {
                option,
                first_index,
            } => write!(
                f,
                "argv[{}]: repeated option {:?} (first at argv[{first_index}])",
                option.index, option.text
            ),
        }
    }
}

impl std::error::Error for Error {}

fn option_like(s: &str) -> bool {
    s.starts_with('-') && s.len() > 1
}

fn token(index: usize, text: &str) -> Token {
    Token {
        index,
        text: text.into(),
    }
}

/// Return this process's command-line arguments after argv[0], lossily decoded to UTF-8.
/// Binaries outside `fleetd-infra` call this instead of `std::env::args` directly so CLI
/// argument acquisition stays centralized in the infra crate.
pub fn process_args() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect()
}

/// Walk argv once, left to right, matching exact spellings (no bundles or
/// abbreviation). Bare `-` is positional. Parsing failure yields no evidence.
/// Callers own the verb, allowed positional counts and meaning of value bytes.
pub fn parse(grammar: Grammar<'_>, argv: &[impl AsRef<str>]) -> Result<Parsed, Error> {
    let mut names = HashMap::new();
    for (flag_index, flag) in grammar.flags.iter().enumerate() {
        for name in std::iter::once(flag.name).chain(flag.aliases.iter().copied()) {
            if !option_like(name)
                || name == "--"
                || name.contains('=')
                || name.contains(char::is_whitespace)
            {
                return Err(Error::InvalidSpelling(name.into()));
            }
            if names.insert(name, flag_index).is_some() {
                return Err(Error::AmbiguousSpelling(name.into()));
            }
        }
    }
    let mut result = Parsed::default();
    let mut previous: Vec<Option<usize>> = vec![None; grammar.flags.len()];
    let mut scanning = true;
    let mut words = argv.iter().enumerate();
    while let Some((i, word)) = words.next() {
        let word = word.as_ref();
        if scanning && word == "--" && grammar.terminator == Terminator::DoubleDash {
            result.terminator_index = Some(i);
            scanning = false;
            continue;
        }
        if !scanning || !option_like(word) {
            if grammar.positionals == Positionals::Reject {
                return Err(Error::UnexpectedPositional(token(i, word)));
            }
            result.remaining.push(token(i, word));
            if grammar.positionals == Positionals::StopAtFirst {
                scanning = false;
            }
            continue;
        }
        let (name, inline) = word
            .split_once('=')
            .map_or((word, None), |(n, v)| (n, Some(v)));
        let Some(&flag_index) = names.get(name) else {
            if grammar.unknown == UnknownOption::Reject {
                return Err(Error::UnknownOption(token(i, word)));
            }
            result.remaining.push(token(i, word));
            continue;
        };
        let flag = &grammar.flags[flag_index];
        let spelling = token(i, name);
        let value = match (flag.arity, inline) {
            (Arity::Switch, None) => None,
            (Arity::Switch | Arity::Value(ValueForm::Next(_)), Some(_)) => {
                return Err(Error::UnexpectedValue(spelling));
            }
            (Arity::OptionalInline, inline) => inline.map(|v| token(i, v)),
            (Arity::Value(ValueForm::Either(_) | ValueForm::Inline), Some(v)) => Some(token(i, v)),
            (Arity::Value(ValueForm::Inline), None) => return Err(Error::MissingValue(spelling)),
            (Arity::Value(ValueForm::Next(rule) | ValueForm::Either(rule)), None) => {
                let Some((j, value)) = words.next() else {
                    return Err(Error::MissingValue(spelling));
                };
                let value = value.as_ref();
                if rule == NextValue::NonOption && option_like(value) {
                    return Err(Error::MissingValue(spelling));
                }
                Some(token(j, value))
            }
        };
        let mut effective = true;
        if let Some(p) = previous[flag_index] {
            match flag.repeat {
                Repeat::Reject => {
                    return Err(Error::RepeatedOption {
                        option: spelling,
                        first_index: result.modes[p].spelling.index,
                    });
                }
                Repeat::First => effective = false,
                Repeat::Last => result.modes[p].effective = false,
                Repeat::All => {}
            }
        }
        if effective {
            previous[flag_index] = Some(result.modes.len());
        }
        result.modes.push(Mode {
            name: flag.name.into(),
            spelling,
            value,
            effective,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gen3 verbs.py `parse`: help stops first, a valued flag wants one value once, an unknown `--word` is not served
    /// unless help follows it, `--` is such a word, and positionals keep their order.
    #[test]
    fn verb_parse_is_gen3_parse() {
        let p = |s: &str| verb_parse(&s.split_whitespace().collect::<Vec<_>>(), &["--seat", "--cwd"], &["--print"]);
        let (words, flags) = p("a --seat s b --print").unwrap();
        assert_eq!(words, ["a", "b"]);
        assert_eq!(flags.get("--seat"), Some(&Some("s".to_owned())));
        assert_eq!(flags.get("--print"), Some(&None));
        assert_eq!(p("--seat"), Err(VerbStop::Usage("--seat wants one value".into())));
        assert_eq!(p("--seat a --seat b"), Err(VerbStop::Usage("--seat wants one value".into())));
        assert_eq!(p("x -h"), Err(VerbStop::Usage("-h asks for usage".into())));
        assert_eq!(p("--bogus"), Err(VerbStop::NotServed("--bogus".into())));
        assert_eq!(p("--bogus --help"), Err(VerbStop::Usage("--help asks for usage".into())));
        assert_eq!(p("--"), Err(VerbStop::NotServed("--".into())));
    }

    const FLAGS: &[FlagSpec<'_>] = &[
        FlagSpec {
            name: "--repo",
            aliases: &["-r"],
            arity: Arity::Value(ValueForm::Either(NextValue::Any)),
            repeat: Repeat::Last,
        },
        FlagSpec {
            name: "--json",
            aliases: &[],
            arity: Arity::Switch,
            repeat: Repeat::Reject,
        },
    ];
    const GRAMMAR: Grammar<'_> = Grammar {
        flags: FLAGS,
        positionals: Positionals::Intermixed,
        unknown: UnknownOption::Reject,
        terminator: Terminator::DoubleDash,
    };

    #[test]
    fn option_values_and_tail_are_not_modes() {
        let parsed = {
            let argv = ["lane", "-r", "--json", "--", "--json", "--repo=x"].map(String::from);
            parse(GRAMMAR, &argv).unwrap()
        };
        assert_eq!(
            parsed.modes,
            vec![Mode {
                name: "--repo".into(),
                spelling: token(1, "-r"),
                value: Some(token(2, "--json")),
                effective: true,
            }]
        );
        assert_eq!(parsed.terminator_index, Some(3));
        assert_eq!(
            parsed.remaining,
            [token(0, "lane"), token(4, "--json"), token(5, "--repo=x")]
        );
    }

    #[test]
    fn consumed_double_dash_is_a_value_not_a_terminator() {
        let parsed = parse(GRAMMAR, &["--repo", "--", "--json"]).unwrap();
        assert_eq!(parsed.terminator_index, None);
        assert_eq!(parsed.modes[0].value, Some(token(1, "--")));
        assert_eq!(parsed.modes[1].name, "--json");
    }

    #[test]
    fn alias_occurrences_share_policy_and_keep_their_actual_spelling() {
        let input = ["--repo=a=b", "-r", "second"];
        for (repeat, expected) in [
            (Repeat::First, vec![0]),
            (Repeat::Last, vec![1]),
            (Repeat::All, vec![0, 1]),
        ] {
            let flags = [FlagSpec { repeat, ..FLAGS[0] }];
            let parsed = parse(
                Grammar {
                    flags: &flags,
                    ..GRAMMAR
                },
                &input,
            )
            .unwrap();
            assert_eq!(
                parsed
                    .effective("--repo")
                    .map(|m| m.spelling.index)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(parsed.modes[0].value, Some(token(0, "a=b")));
            assert_eq!(parsed.modes[1].spelling, token(1, "-r"));
        }
        let flags = [FlagSpec {
            repeat: Repeat::Reject,
            ..FLAGS[0]
        }];
        assert_eq!(
            parse(
                Grammar {
                    flags: &flags,
                    ..GRAMMAR
                },
                &input
            ),
            Err(Error::RepeatedOption {
                option: token(1, "-r"),
                first_index: 0
            })
        );
    }

    #[test]
    fn unknown_and_missing_and_wrong_value_form_are_distinct() {
        assert_eq!(
            parse(GRAMMAR, &["x", "--typo=y"]),
            Err(Error::UnknownOption(token(1, "--typo=y")))
        );
        assert_eq!(
            parse(GRAMMAR, &["-r"]),
            Err(Error::MissingValue(token(0, "-r")))
        );
        assert_eq!(
            parse(GRAMMAR, &["--json="]),
            Err(Error::UnexpectedValue(token(0, "--json")))
        );
        let flags = [FlagSpec {
            arity: Arity::Value(ValueForm::Next(NextValue::NonOption)),
            ..FLAGS[0]
        }];
        let strict = Grammar {
            flags: &flags,
            ..GRAMMAR
        };
        assert_eq!(
            parse(strict, &["--repo", "--json"]),
            Err(Error::MissingValue(token(0, "--repo")))
        );
        assert_eq!(
            parse(strict, &["--repo=x"]),
            Err(Error::UnexpectedValue(token(0, "--repo")))
        );
    }

    #[test]
    fn terminator_and_positional_stop_are_separate_policies() {
        let off = Grammar {
            terminator: Terminator::None,
            ..GRAMMAR
        };
        assert_eq!(
            parse(off, &["--"]),
            Err(Error::UnknownOption(token(0, "--")))
        );
        let stopped = Grammar {
            positionals: Positionals::StopAtFirst,
            ..GRAMMAR
        };
        let parsed = parse(stopped, &["--json", "lane", "--", "-r"]).unwrap();
        assert_eq!(parsed.terminator_index, None);
        assert_eq!(
            parsed.remaining,
            [token(1, "lane"), token(2, "--"), token(3, "-r")]
        );
        let no_data = Grammar {
            positionals: Positionals::Reject,
            ..GRAMMAR
        };
        assert_eq!(
            parse(no_data, &["--", "--json"]),
            Err(Error::UnexpectedPositional(token(1, "--json")))
        );
    }

    #[test]
    fn forwarding_unknowns_keeps_data_but_never_certifies_a_mode() {
        let grammar = Grammar {
            unknown: UnknownOption::Keep,
            ..GRAMMAR
        };
        let parsed = parse(grammar, &["--other=z", "-", "--repo="]).unwrap();
        assert_eq!(parsed.remaining, [token(0, "--other=z"), token(1, "-")]);
        assert_eq!(parsed.modes.len(), 1);
        assert_eq!(parsed.modes[0].value, Some(token(2, "")));
    }

    #[test]
    fn inline_only_and_optional_inline_do_not_consume_the_next_word() {
        let flags = [
            FlagSpec {
                arity: Arity::Value(ValueForm::Inline),
                ..FLAGS[0]
            },
            FlagSpec {
                arity: Arity::OptionalInline,
                ..FLAGS[1]
            },
        ];
        let grammar = Grammar {
            flags: &flags,
            ..GRAMMAR
        };
        assert_eq!(
            parse(grammar, &["--repo", "x"]),
            Err(Error::MissingValue(token(0, "--repo")))
        );
        let parsed = parse(grammar, &["--json=false", "x"]).unwrap();
        assert_eq!(parsed.modes[0].value, Some(token(0, "false")));
        assert_eq!(parsed.remaining, [token(1, "x")]);
    }

    #[test]
    fn ambiguous_grammar_refuses_before_any_argv() {
        let flags = [
            FLAGS[0],
            FlagSpec {
                aliases: &["-r"],
                ..FLAGS[1]
            },
        ];
        let grammar = Grammar {
            flags: &flags,
            ..GRAMMAR
        };
        assert_eq!(
            parse(grammar, &[] as &[&str]),
            Err(Error::AmbiguousSpelling("-r".into()))
        );
    }

    #[test]
    fn invalid_spellings_and_self_aliases_refuse_before_any_argv() {
        for bad in ["", "-", "--", "repo", "--repo=x", "--re po", "--repo\t"] {
            let flags = [FlagSpec {
                name: bad,
                ..FLAGS[0]
            }];
            let grammar = Grammar {
                flags: &flags,
                ..GRAMMAR
            };
            assert_eq!(
                parse(grammar, &[] as &[&str]),
                Err(Error::InvalidSpelling(bad.into()))
            );
        }
        let self_alias = [FlagSpec {
            aliases: &["--repo"],
            ..FLAGS[0]
        }];
        assert_eq!(
            parse(
                Grammar {
                    flags: &self_alias,
                    ..GRAMMAR
                },
                &[] as &[&str],
            ),
            Err(Error::AmbiguousSpelling("--repo".into()))
        );
        let dup_names = [
            FLAGS[0],
            FlagSpec {
                aliases: &[],
                ..FLAGS[0]
            },
        ];
        assert_eq!(
            parse(
                Grammar {
                    flags: &dup_names,
                    ..GRAMMAR
                },
                &[] as &[&str],
            ),
            Err(Error::AmbiguousSpelling("--repo".into()))
        );
    }

    #[test]
    fn double_dash_tail_keeps_nested_double_dash_and_short_flags() {
        let parsed = parse(GRAMMAR, &["--", "--", "-x", "--foo=bar"]).unwrap();
        assert_eq!(parsed.terminator_index, Some(0));
        assert!(parsed.modes.is_empty());
        assert_eq!(
            parsed.remaining,
            [token(1, "--"), token(2, "-x"), token(3, "--foo=bar"),]
        );
        let no_data = Grammar {
            positionals: Positionals::Reject,
            ..GRAMMAR
        };
        let empty_tail = parse(no_data, &["--json", "--"]).unwrap();
        assert_eq!(empty_tail.terminator_index, Some(1));
        assert!(empty_tail.remaining.is_empty());
    }

    #[test]
    fn switch_inline_values_short_clusters_and_non_option_values() {
        for raw in ["--json=false", "--json=bogus"] {
            assert_eq!(
                parse(GRAMMAR, &[raw]),
                Err(Error::UnexpectedValue(token(0, "--json")))
            );
        }
        let short_flags = [
            FlagSpec {
                name: "-a",
                aliases: &[],
                arity: Arity::Switch,
                repeat: Repeat::Reject,
            },
            FlagSpec {
                name: "-b",
                aliases: &[],
                arity: Arity::Switch,
                repeat: Repeat::Reject,
            },
        ];
        let short_grammar = Grammar {
            flags: &short_flags,
            ..GRAMMAR
        };
        assert_eq!(
            parse(short_grammar, &["-ab"]),
            Err(Error::UnknownOption(token(0, "-ab")))
        );
        assert_eq!(
            parse(short_grammar, &["-z"]),
            Err(Error::UnknownOption(token(0, "-z")))
        );

        let non_opt = [FlagSpec {
            arity: Arity::Value(ValueForm::Either(NextValue::NonOption)),
            ..FLAGS[0]
        }];
        let grammar = Grammar {
            flags: &non_opt,
            ..GRAMMAR
        };
        let inline_neg = parse(grammar, &["--repo=-1"]).unwrap();
        assert_eq!(inline_neg.modes[0].value, Some(token(0, "-1")));
        assert_eq!(
            parse(grammar, &["--repo", "-1"]),
            Err(Error::MissingValue(token(0, "--repo")))
        );
        assert_eq!(
            parse(grammar, &["--repo", "--"]),
            Err(Error::MissingValue(token(0, "--repo")))
        );
        let bare_dash = parse(grammar, &["--repo", "-"]).unwrap();
        assert_eq!(bare_dash.modes[0].value, Some(token(1, "-")));
    }

    #[test]
    fn repeat_first_validates_superseded_occurrences_and_last_tracks_three() {
        let first_flags = [FlagSpec {
            repeat: Repeat::First,
            ..FLAGS[0]
        }];
        assert_eq!(
            parse(
                Grammar {
                    flags: &first_flags,
                    ..GRAMMAR
                },
                &["--repo", "first", "--repo"],
            ),
            Err(Error::MissingValue(token(2, "--repo")))
        );

        let parsed = parse(GRAMMAR, &["--repo", "a", "-r", "b", "--repo=c"]).unwrap();
        assert_eq!(parsed.modes.len(), 3);
        let effective: Vec<_> = parsed
            .effective("--repo")
            .map(|m| (m.spelling.index, m.value.as_ref().map(|v| v.text.as_str())))
            .collect();
        assert_eq!(effective, vec![(4, Some("c"))]);
    }
}
