//! The two regex dialects a settings word list can hold, read without a regex engine (gen5 vendors none; `address.rs` already
//! hand-codes its own matchers).
//!
//! gen3 compiles `needs_act.urgent_words` / `needs_act.urgent_over_fyi_words` as `\b(?:A|B|...)\b`, case-insensitive, where each
//! entry is a word (`outage`) or a small pattern (`due\s+(?:by|before|at|in)`). Catalog defaults use exactly: literal text,
//! `\s`, `\s+`, `?`, `+`, `(?:`…`)` and `|`. A list this reader cannot compile answers `None`, and every caller treats that as
//! "unclassifiable is ACT" (gen3 needs_act._urgency_re), never as "nothing urgent here".
//!
//! `chat.dm_ask_words` is compiled by gen3 as loose `re.search(r"(?<![a-z0-9])%s(?![a-z0-9])", low)` per entry, plus anchored
//! imperative entries (`^verb`). Here an entry is matched as a literal word/phrase with those same edges, and an anchored entry
//! is matched at the head of a sentence by the caller; the one group gen3's list has, `(you)`, reads as its inner text.

/// One pattern in the small dialect: a sequence of items, each of which may be optional (`?`) or repeated (`+`), where an item
/// is a literal run, a class (`\s`), or a group of alternatives that is itself a sequence of such items.
#[derive(Debug, Clone)]
enum Item {
    Run(Vec<char>),
    Space,
    Group(Vec<Pattern>),
}

#[derive(Debug, Clone, Default)]
struct Pattern {
    items: Vec<(Item, Quantifier)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quantifier {
    One,
    Optional,
    Plus,
}

/// A compiled settings word list: each entry an alternative, matched whole-word (`\b(?:...)\b`) by [`WordList::hits`].
#[derive(Debug, Clone, Default)]
pub struct WordList {
    entries: Vec<Pattern>,
}

impl WordList {
    /// Compile `words` the way gen3 does, or `None` when any entry leaves the dialect (gen3's `re.error` arm).
    pub fn compile(words: &[String]) -> Option<WordList> {
        let entries = words
            .iter()
            .map(|w| {
                let t: Vec<char> = w.chars().collect();
                let (mut alts, at) = parse_alts(&t, 0, false)?;
                (at == t.len()).then(|| {
                    if alts.len() == 1 {
                        alts.pop().unwrap_or_default()
                    } else {
                        Pattern { items: vec![(Item::Group(alts), Quantifier::One)] }
                    }
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(WordList { entries })
    }

    /// Does the text carry any entry as a whole word? `\b` in gen3 is a Python word boundary, which this crate's `py_word`
    /// answers (`\w` = alphanumeric or `_`, Python's own class).
    pub fn hits(&self, text: &str) -> bool {
        let t: Vec<char> = text.to_lowercase().chars().collect();
        (0..t.len()).any(|i| {
            // A match at the string's head has no character before it: `\b` holds there (Python's own rule). `saturating_sub`
            // would hand `t[0]` to the left check at `i == 0` and reject every head match.
            boundary(i.checked_sub(1).and_then(|j| t.get(j).copied()))
                && self.entries.iter().any(|p| {
                    let mut end = 0;
                    p.match_at(&t, i, &mut end) && boundary(t.get(end).copied())
                })
        })
    }
}

/// Python's `\b` at a position: the two characters on either side disagree about being a word character.
fn boundary(next: Option<char>) -> bool {
    next.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
}

impl Pattern {
    /// Try to match at `i`, returning whether it matched and where it ended (the LONGEST match for a `+` item).
    fn match_at(&self, t: &[char], i: usize, end: &mut usize) -> bool {
        self.match_from(t, i, 0, end)
    }

    fn match_from(&self, t: &[char], i: usize, at: usize, end: &mut usize) -> bool {
        let Some((item, quant)) = self.items.get(at) else {
            *end = i;
            return true;
        };
        match quant {
            Quantifier::One => item.match_one(t, i).is_some_and(|next| self.match_from(t, next, at + 1, end)),
            Quantifier::Optional => {
                item.match_one(t, i).is_some_and(|next| self.match_from(t, next, at + 1, end))
                    || self.match_from(t, i, at + 1, end)
            }
            Quantifier::Plus => {
                let Some(mut next) = item.match_one(t, i) else { return false };
                let mut ends = vec![next];
                while next != i {
                    let Some(more) = item.match_one(t, next).filter(|&m| m != next) else { break };
                    next = more;
                    ends.push(next);
                }
                ends.into_iter().rev().any(|e| self.match_from(t, e, at + 1, end))
            }
        }
    }
}

impl Item {
    fn match_one(&self, t: &[char], i: usize) -> Option<usize> {
        match self {
            Item::Run(want) => t.get(i..i + want.len()).filter(|s| *s == want.as_slice()).map(|_| i + want.len()),
            Item::Space => t.get(i).filter(|c| crate::address::py_space(**c)).map(|_| i + 1),
            Item::Group(alts) => alts
                .iter()
                .filter_map(|alt| {
                    let mut end = 0;
                    alt.match_at(t, i, &mut end).then_some(end)
                })
                .max(),
        }
    }
}

fn parse_quant(t: &[char], i: &mut usize, default: Quantifier) -> Quantifier {
    match t.get(*i) {
        Some('?') => {
            *i += 1;
            Quantifier::Optional
        }
        Some('+') => {
            *i += 1;
            Quantifier::Plus
        }
        _ => default,
    }
}

fn parse_alts(t: &[char], mut i: usize, in_group: bool) -> Option<(Vec<Pattern>, usize)> {
    let mut alts = Vec::new();
    loop {
        let (pat, next) = parse_seq(t, i, in_group)?;
        alts.push(pat);
        i = next;
        if t.get(i) == Some(&'|') {
            i += 1;
        } else {
            return Some((alts, i));
        }
    }
}

fn parse_seq(t: &[char], mut i: usize, in_group: bool) -> Option<(Pattern, usize)> {
    let mut items: Vec<(Item, Quantifier)> = Vec::new();
    while i < t.len() {
        let c = t[i];
        if c == '|' || (in_group && c == ')') {
            break;
        }
        let item = match c {
            '(' => {
                // `(?:` opens a non-capturing group; a bare `(` opens a capturing one. Neither changes what matches.
                let j = if matches!(t.get(i + 1..i + 3), Some(['?', ':'])) { i + 3 } else { i + 1 };
                let (mut alts, close) = parse_alts(t, j, true)?;
                if t.get(close) != Some(&')') {
                    return None;
                }
                i = close + 1;
                if alts.len() == 1 {
                    let mut inner = alts.pop()?;
                    // A one-alternative group splices its items in, so `(?:x)+` repeats the group's last item as gen3 does.
                    if inner.items.len() == 1 {
                        let (spliced, quant) = inner.items.pop()?;
                        items.push((spliced, parse_quant(t, &mut i, quant)));
                        continue;
                    }
                    Item::Group(vec![inner])
                } else {
                    Item::Group(alts)
                }
            }
            '\\' => {
                let esc = *t.get(i + 1)?;
                i += 2;
                match esc {
                    's' => Item::Space,
                    'b' | 'S' | 'd' | 'w' => return None, // a class this reader does not model: the list is uncompilable
                    other => Item::Run(vec![other]),
                }
            }
            c if "^$.[]{}*".contains(c) => return None,
            _ => {
                let start = i;
                while i < t.len() && !"\\|()?+^$.[]{}*".contains(t[i]) {
                    i += 1;
                }
                Item::Run(t[start..i].to_vec())
            }
        };
        let quant = parse_quant(t, &mut i, Quantifier::One);
        items.push((item, quant));
    }
    Some((Pattern { items }, i))
}

// ---------------------------------------------------------------------------
// the ask list: literal words and phrases with edges, anchored imperatives
// ---------------------------------------------------------------------------

/// `chat.dm_ask_words`, split into what gen3's `asks` reads from it: the loose detectors (whole words/phrases, matched anywhere
/// with an alphanumeric edge) and the anchored imperatives (`^verb`, matched at a sentence's head). `None` when the list does not
/// read (gen3 answers ACT then).
#[derive(Debug, Clone, Default)]
pub struct AskWords {
    loose: Vec<Vec<char>>,
    verbs: Vec<String>,
}

impl AskWords {
    pub fn compile(words: &[String]) -> Option<AskWords> {
        let mut out = AskWords::default();
        for w in words {
            let low = w.to_lowercase();
            if let Some(verb) = low.strip_prefix('^') {
                if verb.is_empty() {
                    return None;
                }
                out.verbs.push(verb.to_string());
            } else {
                // gen3 keeps the group: `(you)` is a real alternative of one literal, so its text is what matches.
                let chars: Vec<char> = low.chars().filter(|c| *c != '(' && *c != ')').collect();
                if chars.is_empty() {
                    return None;
                }
                out.loose.push(chars);
            }
        }
        Some(out)
    }

    /// Any loose entry as a whole word/phrase anywhere in `low` (`(?<![a-z0-9])...(?![a-z0-9])`).
    pub fn loose_hit(&self, low: &str) -> bool {
        let t: Vec<char> = low.chars().collect();
        self.loose.iter().any(|want| {
            (0..t.len()).any(|i| {
                t.get(i..i + want.len()) == Some(want.as_slice())
                    && i.checked_sub(1).and_then(|j| t.get(j)).is_none_or(|c| !c.is_ascii_alphanumeric())
                    && t.get(i + want.len()).is_none_or(|c| !c.is_ascii_alphanumeric())
            })
        })
    }

    /// Is `word` (a sentence's first word, casefolded) an anchored imperative?
    pub fn verb(&self, word: &str) -> bool {
        self.verbs.iter().any(|v| v == word)
    }

    pub fn verbs(&self) -> &[String] {
        &self.verbs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_urgency_dialect_matches_whole_words_and_phrases() {
        let list = WordList::compile(&words(&["outage", r"due\s+(?:by|before|at|in)", "p0"]))
            .expect("compiles");
        assert!(list.hits("we have an outage"));
        assert!(!list.hits("outages are fine"), "a whole word, not a prefix");
        assert!(list.hits("due before friday"));
        assert!(list.hits("due   in  an hour"), r"\s+ takes the run");
        assert!(!list.hits("due later"));
        assert!(list.hits("P0 today"), "case-insensitive");
        assert!(!list.hits("p01"), "p0 is not a prefix of p01");
    }

    #[test]
    fn an_unreadable_branch_refuses_the_whole_list() {
        assert!(WordList::compile(&words(&["[a-z]+"])).is_none());
        assert!(WordList::compile(&words(&["a\\d"])).is_none());
        let list = WordList::compile(&words(&["expir(?:e|es|ed|ing|y)"]))
            .expect("the catalog's own shape compiles");
        assert!(list.hits("this expires soon") && list.hits("expiry"));
        assert!(
            !list.hits("expiration"),
            "gen3's own branches stop at expiry"
        );
    }

    #[test]
    fn the_ask_list_keeps_loose_words_and_anchored_verbs() {
        let ask = AskWords::compile(&words(&["please", "can you", "(you)", "^land", "^do"]))
            .expect("compiles");
        assert!(ask.loose_hit("please look"));
        assert!(ask.loose_hit("can you look"));
        assert!(ask.loose_hit("this is for you"));
        assert!(
            !ask.loose_hit("your row"),
            "`you` does not match inside `your`"
        );
        assert!(ask.verb("land") && ask.verb("do"));
        assert!(!ask.verb("don't"));
        assert_eq!(ask.verbs(), ["land".to_string(), "do".to_string()]);
    }
}
