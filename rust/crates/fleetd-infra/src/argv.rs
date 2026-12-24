//! Lex already-split arguments using a verb's own grammar. No shell splitting,
//! global flags, inherited help, value conversion, or command execution.

pub mod flag;

pub use flag::{close_match, guard_tail, suggest, unknown_flag};

pub fn asks_help<S: AsRef<str>>(words: &[S]) -> bool {
    words.iter().map(AsRef::as_ref).take_while(|w| *w != "--").any(|w| w == "--help" || w == "-h")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerbStop {
    Usage(String),
    NotServed(String),
}

pub type VerbFlags = std::collections::BTreeMap<String, Option<String>>;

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

}
