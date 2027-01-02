//! A chat row that quotes the owner, tied to the prompt he typed. The owner's record (`quote_check.record_file`) already
//! holds every prompt proven his, and the quote check reads it at the seat that quotes; this carries the proof with the
//! row, so a seat that was not there reads his words instead of asking him again.
//!
//! The post door stamps [`FIELD`] with the ids of the prompts a row's quotes stand in ([`links`]), a commit that names an
//! id its text does not quote is refused ([`refusal`]), and `fleet chat read --id` prints the prompt behind each quote, or
//! that no record holds it ([`shown`]). The read asks the record again: the stamp says where to look, never that it is so.
//!
//! A quote that is not word for word his names the nearest prompt instead, to be read beside it; that proves nothing.
//! What he types in his signed-in console is a prompt too: [`keep_typed`] records it as the console posts it. What he says by
//! phone is kept beside it and typed by nobody: a quote of it reads "heard by phone", and backs nothing.
//!
//! "proven" is a quote that is his whole prompt. A whole sentence of a longer one is said to be his own words, plainly; words
//! from inside a sentence are his too, and the reader is sent to the sentence, since a "do not" may stand before them.

use crate::ackop_cache::{load_directive_acts, owner_matches, owner_prompts, withdrawn, DirectiveActs, OwnerPrompt, OwnerPrompts};
use crate::ownerrelay::OwnerRow;
use crate::post::Sender;
use crate::render::{launder, Row};
use crate::settings::Settings;
use crate::store::ChatStore;
use crate::types::ChatRow;
use fleetd_infra::fs::LockGuard;
use fleetd_infra::ownerwords::{excerpt, find_span, fold, lower_in_place, people_path, strip_pasted, Span};
use fleetd_infra::regex::{python, Regex};
use fleetd_room::people::{By, Person, Role};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The row field: the ids of the owner's prompts this row quotes.
pub const FIELD: &str = "owner_words";
/// Stands around a quote's number while its sentence is read; a span that holds one is two quotes read as one, and is dropped.
const MARK: char = '\u{1}';
/// The words a quote needs to be told from any other prompt's: "being checked" stands in a prompt of a month ago.
const OWN_WORDS: usize = 4;
/// The wait for the record's folder lock, as the prompt-time writer waits.
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(5);
/// The words in a row that tell where a tidied quote came from.
const RUN: usize = 3;
/// One run in this many must stand in a prompt for it to be named: a half, so words any two prompts share name none.
const HALF: usize = 2;
/// The most prompts one row links, and the most unproven quotes one read names.
const LINKS_MAX: usize = 8;
/// The characters of a record id a reader is shown, as the quote check cites one.
pub(crate) const ID_SHOWN: usize = 8;
/// The characters of a stamp up to its minute.
const TO_THE_MINUTE: usize = 16;
/// The messages either side of the prompt the printed command starts with; the question he answered can be further back.
pub(crate) const AROUND: usize = 4;
/// How much of one prompt a read shows, around the quote, and of what he was answering.
const PROMPT_CHARS: usize = 1500;
/// How far back a quote that is his whole short prompt is looked for at the sender's pane.
const SHORT_WINDOW_S: i64 = 24 * 3600;
/// How many of the record's newest places are looked at for the answers before a row.
const ANSWERS_WALK: usize = 64;

struct Quote {
    text: String,
    /// Its own sentence names him, or a label at the head of its paragraph does (`[OWNER, his five answers]`), so a miss is
    /// worth saying.
    his: bool,
}

/// What a row says of him: its quoted spans and the record ids it names.
struct Said {
    quotes: Vec<Quote>,
    named: Vec<String>,
    /// A quote with another inside it is dropped from `quotes`: what the row says of him is not all read.
    dropped: bool,
}

/// A quote-check setting: the override, else the one shipped default the quote check itself reads.
pub(crate) fn setting(settings: &Settings, key: &str) -> Value {
    settings.lookup(key).unwrap_or(Value::Null)
}

pub(crate) fn holds_word(low: &str, word: &str) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
    !word.is_empty()
        && low.match_indices(word).any(|(at, _)| edge(low[..at].chars().next_back()) && edge(low[at + word.len()..].chars().next()))
}

/// Phrases attributing speech to the owner (formerly `quote_check.subject_words`).
const QUOTE_SUBJECT_WORDS: &[&str] = &[
    "owner", "per the owner", "his ruling", "his rule", "his word", "his words", "his correction",
    "his line", "his cap", "his limit", "his call", "his order", "his ask", "his decision",
    "his veto", "his goal", "his request", "he said", "he says", "he set", "he ruled", "he wants",
    "he asked", "he told", "he decided", "he repeated", "he wrote", "he approved", "your ruling",
    "your correction", "you ruled", "you said",
];
/// Minimum character length of a quoted span matched against owner-words (formerly `quote_check.quote_min_chars`).
const QUOTE_MIN_CHARS: usize = 8;

fn said(text: &str, settings: &Settings) -> Option<Said> {
    static RX: OnceLock<[Regex; 5]> = OnceLock::new();
    let [double, curly, single, record, stop] = RX.get_or_init(|| {
        [r#""([^"\n]+)""#, "\u{201c}([^\u{201d}\n]+)\u{201d}", r"(?:^|[^A-Za-z0-9])'([^'\n]+)'", r"(?i)\brecord\s+([0-9a-f]{8}[0-9a-f-]*)", r"[.!?]\s|\n"]
            .map(|p| python(p).expect("a fixed pattern compiles"))
    });
    if !text.contains(['"', '\'', '\u{201c}']) && !record.is_match(text) {
        return None;
    }
    let mut names = crate::postop::owner_names(settings);
    // "You said" in a row to a seat is that seat's.
    names.extend(QUOTE_SUBJECT_WORDS.iter().map(|w| w.to_lowercase()).filter(|w| !w.starts_with("you")));
    let (mut quotes, mut any) = (Vec::new(), false);
    let names_him = |s: &str| {
        let low = lower_in_place(&fold(s));
        names.iter().any(|n| holds_word(&low, n))
    };
    for para in text.split("\n\n") {
        // Each quote leaves its number behind, so a stop inside it ends no sentence and his name inside it names nobody.
        let (mut rest, first) = (para.to_string(), quotes.len());
        for rx in [double, curly, single] {
            let mut left = String::with_capacity(rest.len());
            let mut from = 0;
            for got in rx.captures_iter(&rest) {
                let (Some(all), Some(span)) = (got.get(0), got.get(1)) else { continue };
                left.push_str(&rest[from..all.start()]);
                left.push_str(&format!(" {MARK}{}{MARK} ", quotes.len()));
                quotes.push(Quote { text: span.as_str().trim().to_string(), his: false });
                from = all.end();
            }
            left.push_str(&rest[from..]);
            rest = left;
        }
        any |= names_him(&rest);
        let label = rest.split([':', ']', MARK]).next().unwrap_or("");
        let opens = rest[label.len()..].starts_with(']') && !stop.is_match(label.trim_start()) && names_him(label);
        for sentence in stop.split(&rest) {
            let low = lower_in_place(&fold(sentence));
            for (n, q) in quotes.iter_mut().enumerate().skip(first) {
                q.his |= low.split_once(&format!("{MARK}{n}{MARK}")).is_some_and(|(before, after)| opens || gives(before, after, &names));
            }
        }
    }
    let dropped = quotes.iter().any(|q| q.text.contains(MARK));
    quotes.retain(|q| {
        !q.text.contains(MARK) && q.text.chars().any(char::is_alphanumeric) && (q.his || q.text.split_whitespace().count() >= OWN_WORDS)
    });
    let named: Vec<String> = record.captures_iter(text).filter_map(|c| c.get(1)).map(|m| m.as_str().trim_end_matches('-').to_lowercase()).collect();
    (any && !(quotes.is_empty() && named.is_empty())).then_some(Said { quotes, named, dropped })
}

/// The places of `names` in `low` that stand as words, each with whether it is the bare word `owner`.
fn places<'a>(low: &'a str, names: &'a [String]) -> impl Iterator<Item = (usize, usize, bool)> + 'a {
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '/'));
    names.iter().filter(|n| !n.is_empty()).flat_map(move |n| low.match_indices(n.as_str()).map(move |(at, w)| (at, at + w.len(), n == "owner")))
        .filter(move |(at, end, _)| edge(low[..*at].chars().next_back()) && edge(low[*end..].chars().next()))
}

/// Whether a sentence gives him the quote between `before` and `after`: he stands right before it as its speaker, or right after
/// it. His name elsewhere in the sentence gives him nothing, nor does an owner that is a role ("each owner", "owner some-seat"),
/// nor what is written to him. `rules/quote_check.ts` (`given`) reads a row about to be sent by the same shapes.
fn gives(before: &str, after: &str, names: &[String]) -> bool {
    const ROLE: &[&str] = &["an", "its", "their", "each", "no", "one", "every", "any", "whose", "last", "largest", "another"];
    const TO_HIM: &[&str] = &["for", "to", "on"];
    const SPEAKS: &[&str] = &["said", "says", "asked", "asks", "wrote", "told", "ruled", "decided", "answered"];
    /// His verb stands within this many words after him, and he within this many after a quote that comes first.
    const VERB_WITHIN: usize = 2;
    const AFTER_MOST: usize = 4;
    const JOINS: &[&str] = &["and", "or", "then", "also"];
    const AFTER: &[&str] = &["is", "was", "are", "were", "as", "per", "from", "by", "in", "the", "said", "says", "asked", "wrote", "ruled", "decided", "told", "approved"];
    let spoken = places(before, names).any(|(at, end, bare)| {
        let lead: Vec<&str> = before[..at].split_whitespace().collect();
        let lead = lead.strip_suffix(&["the"]).unwrap_or(&lead);
        let gap = &before[end..];
        let last = lead.last().copied().unwrap_or("");
        // After his own verb of speech he keeps the sentence, unless another speaks before the quote.
        let verbed = before[at..end].split_whitespace().chain(lettered(gap).take(VERB_WITHIN)).any(|w| SPEAKS.contains(&w));
        let named = |w: &str| w.contains('-') && w.starts_with(|c: char| c.is_alphabetic());
        if bare && (ROLE.contains(&last) || gap.split_whitespace().next().is_some_and(named)) {
            return false;
        }
        let to_him = TO_HIM.contains(&last) && lead.iter().rev().nth(1) != Some(&"according");
        !(to_him && !gap.starts_with("'s")) && match (gap.find(MARK), gap.rfind(MARK)) {
            // Several quotes of one speaker: joined to each other, the first given to him.
            (Some(first), Some(last)) => reaches(&gap[..first], verbed) && lettered(&gap[last..]).all(|w| JOINS.contains(&w)),
            _ => reaches(gap, verbed),
        }
    });
    spoken || places(after, names).any(|(at, _, _)| {
        let gap = &after[..at];
        !gap.contains([MARK, ';', ':', '|']) && lettered(gap).count() <= AFTER_MOST && lettered(gap).all(|w| AFTER.contains(&w))
    })
}

/// The words of `text` that hold a letter, without the marks around them.
fn lettered(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric())).filter(|w| w.contains(char::is_alphabetic))
}

/// Whether `gap`, the text between him and a quote after him, still gives him the quote; `verbed`: his own verb of speech opens it.
fn reaches(gap: &str, verbed: bool) -> bool {
    const MOST: usize = 12;
    const OPENED: usize = 3;
    const ENDS: &[&str] = &["but", "while", "whereas", "instead", "without"];
    const OTHER: &[&str] = &["say", "says", "said", "reads", "print", "prints", "printed", "answer", "answers", "answered", "wrote", "called", "named"];
    let words: Vec<&str> = lettered(gap.strip_prefix("'s").unwrap_or(gap)).filter(|w| !matches!(*w, "am" | "pm" | "pt" | "z" | "verbatim")).collect();
    let other = words.iter().skip(2).any(|w| OTHER.contains(w));
    if verbed {
        return !other;
    }
    let dashed = gap.split_whitespace().any(|w| matches!(w, "-" | "\u{2013}" | "\u{2014}"));
    !gap.contains([';', '|'])
        && words.len() <= MOST
        && !(dashed && words.len() > 1)
        && gap.matches(')').count() <= gap.matches('(').count()
        && gap.split_once(':').is_none_or(|(_, opened)| lettered(opened).count() <= OPENED)
        && !words.iter().any(|w| ENDS.contains(w))
        && !other
}

struct OwnerWords {
    prompts: Arc<OwnerPrompts>,
    acts: Arc<DirectiveActs>,
    gone: Box<dyn Fn(&str) -> bool>,
    owners: Vec<String>,
}

impl OwnerWords {
    fn open(store: &ChatStore, settings: &Settings) -> Result<Self, String> {
        Self::open_at(&crate::ackop::owner_record_path(store, settings), settings)
    }

    fn open_at(path: &Path, settings: &Settings) -> Result<Self, String> {
        let gone = Box::new(withdrawn(path)?);
        let acts_path = fleetd_infra::ownerwords::acts_path(path);
        let acts = load_directive_acts(&acts_path).map_err(|e| format!("the directives file {} does not read: {e}", acts_path.display()))?;
        Ok(Self { prompts: owner_prompts(path)?, acts, gone, owners: crate::postop::owner_names(settings) })
    }

    fn at(&self, n: usize) -> &OwnerPrompt {
        self.prompts.at(n)
    }

    /// Those of `places` that stand, newest first.
    fn standing(&self, mut places: Vec<usize>) -> Vec<usize> {
        places.retain(|n| !(self.gone)(&self.at(*n).row.id));
        places.sort_by_key(|n| (std::cmp::Reverse(self.at(*n).at), *n));
        places
    }

    /// The prompt a row names by `word`, its id or the start of one: None when two prompts share it.
    fn named(&self, word: &str) -> Option<usize> {
        let hits = self.standing(self.prompts.named(word));
        let first = *hits.first()?;
        hits.iter().all(|n| self.at(*n).row.id == self.at(first).row.id).then_some(first)
    }

    /// Whether `p` was typed at or before `ts` (a prompt typed after the row is never its source).
    fn before(p: &OwnerPrompt, ts: Option<i64>) -> bool {
        p.at.is_some_and(|at| ts.is_some_and(|t| at <= t))
    }

    /// A prompt typed at `by.0`'s own pane (or sent to it from the console) within the last day whose whole text is `quote`.
    fn short_here(&self, p: &OwnerPrompt, quote: &str, by: (&str, Option<i64>)) -> bool {
        let (sender, Some(ts)) = by else { return false };
        p.at.is_some_and(|at| at <= ts && ts - at <= SHORT_WINDOW_S)
            && p.row.is_typed_at(sender, &self.acts)
            && edged(&p.low) == edged(quote)
    }

    /// Whether `p` proves `quote` without the row explicitly naming `record <id>`.
    fn matches_unlinked(&self, p: &OwnerPrompt, quote: &str, by: (&str, Option<i64>), min: usize) -> bool {
        if distinct(quote, min) {
            Self::before(p, by.1) && p.holds(quote, min)
        } else {
            self.short_here(p, quote, by)
        }
    }

    /// The prompt `quote` stands in: one the row explicitly names, else one it stamped (checked against `by`), else the newest typed before the row.
    /// `hidden` places are prompts whose words this reader may not see (a private message): they never prove a quote.
    fn find(&self, quote: &str, named: &[usize], stamped: &[usize], by: (&str, Option<i64>), min: usize, hidden: &dyn Fn(usize) -> bool) -> Option<usize> {
        if let Some(n) = named.iter().copied().find(|n| self.at(*n).holds(quote, min)) {
            return Some(n);
        }
        if let Some(n) = stamped.iter().copied().find(|n| self.matches_unlinked(self.at(*n), quote, by, min)) {
            return Some(n);
        }
        if distinct(quote, min) {
            // His own prompt before another's text that quotes the same words, however new that is.
            let mut hits = self.standing(self.prompts.holding(&Span::of(quote)));
            hits.retain(|n| !hidden(*n) && Self::before(self.at(*n), by.1));
            return hits.iter().find(|n| his_alone(&self.at(**n).row, &self.owners)).or(hits.first()).copied();
        }
        self.standing(self.prompts.whole(&edged(quote))).into_iter().filter(|n| !hidden(*n)).find(|n| self.short_here(self.at(*n), quote, by))
    }

    /// His last answers before a row typed at `ts`, newest first, each with the question that stood before it.
    fn answered(&self, ts: Option<i64>) -> Vec<(usize, crate::ownerasked::Asked)> {
        let Some(ts) = ts else { return Vec::new() };
        let places: Vec<usize> = (0..self.prompts.len())
            .filter(|n| {
                let p = self.at(*n);
                p.row.line.is_some()
                    && p.row.not_his.is_none()
                    && p.at.is_some_and(|at| at <= ts && ts - at <= SHORT_WINDOW_S)
                    && his_alone(&p.row, &self.owners)
            })
            .collect();
        let asked = |n: usize| crate::ownerasked::asked(&self.at(n).row, &[]).map(|a| (n, a));
        self.standing(places).into_iter().take(ANSWERS_WALK).filter_map(asked).take(LINKS_MAX).collect()
    }

    /// The prompt a tidied quote was most likely taken from: the one holding the most of its runs of [`RUN`] words, at least
    /// [`HALF`] of them. It is named to be read beside the quote, and proves nothing.
    fn nearest(&self, quote: &str, ts: Option<i64>) -> Option<usize> {
        let low = lower_in_place(&fold(quote)).replace(['\u{2026}'], " ").replace("...", " ");
        let words: Vec<&str> = low.split_whitespace().collect();
        let runs: Vec<String> = words.windows(RUN).map(|w| w.join(" ")).collect();
        // A prompt that holds enough runs misses at most the rest, so it holds one of any that are one more than the rest:
        // the ones whose middle word the fewest prompts hold are asked for.
        let enough = runs.len().div_ceil(HALF);
        let mut held: Vec<Vec<usize>> = words.windows(RUN).map(|w| self.prompts.with_word(w[RUN / 2])).collect();
        held.sort_by_key(Vec::len);
        held.truncate(runs.len() - enough + 1);
        let mut places = held.concat();
        places.sort_unstable();
        places.dedup();
        places.retain(|n| Self::before(self.at(*n), ts));
        let mut best = (0, None);
        for n in self.standing(places) {
            let got = runs.iter().filter(|r| self.at(n).low.contains(r.as_str())).count();
            if got > best.0 {
                best = (got, Some(n));
            }
        }
        best.1.filter(|_| best.0 >= enough)
    }
}

impl OwnerPrompt {
    fn holds(&self, quote: &str, min: usize) -> bool {
        if distinct(quote, min) {
            find_span(&self.low, quote).is_some()
        } else {
            holds_word(&self.low, &lower_in_place(&fold(quote)))
        }
    }

    /// His words around byte `at` of them, or that they are held back.
    fn shown(&self, at: usize, settings: &Settings) -> String {
        if !clean(&self.row.text, settings) {
            return "    the prompt also holds what looks like a secret, so it is not shown".to_string();
        }
        let at = self.low[..at].chars().count();
        format!("    {}: \"{}\"", if self.row.phoned { "what was heard" } else { "the prompt" }, launder(&excerpt(&fold(&strip_pasted(&self.row.text)), at, PROMPT_CHARS)))
    }

    fn short(&self) -> String {
        self.row.id.chars().take(ID_SHOWN).collect()
    }
}

/// A stamp in whole seconds: the record's carry milliseconds, a row's do not.
pub(crate) fn stamp_s(at: &str) -> Option<i64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(at).map(|t| t.unix_parts().0)
}

/// Long enough to be looked up in every prompt of his; a shorter one needs its record named, or to be a whole prompt.
fn distinct(quote: &str, min: usize) -> bool {
    quote.chars().count() >= min && quote.split_whitespace().count() >= OWN_WORDS
}

/// Each prompt the row quotes with the quotes standing in it, and what no prompt of his holds.
struct Found {
    proven: Vec<(usize, Vec<String>)>,
    /// What no prompt of his holds, each with the prompt it reads like, if one does.
    missing: Vec<(String, Option<usize>)>,
}

fn find_all(said: &Said, record: &OwnerWords, stamped: &[&str], by: (&str, Option<i64>), min: usize, hidden: &dyn Fn(usize) -> bool) -> Found {
    let mut out = Found { proven: Vec::new(), missing: Vec::new() };
    let mut named: Vec<usize> = Vec::new();
    for word in &said.named {
        match record.named(word).filter(|n| !hidden(*n) && OwnerWords::before(record.at(*n), by.1)) {
            Some(n) if !named.contains(&n) => {
                named.push(n);
                out.proven.push((n, Vec::new()));
            }
            Some(_) => {}
            None => out.missing.push((format!("record {word}"), None)),
        }
    }
    let naming = !named.is_empty();
    let stamped_idx: Vec<usize> = stamped.iter().filter_map(|id| record.named(id)).filter(|n| !hidden(*n)).collect();
    for quote in &said.quotes {
        match record.find(&quote.text, &named, &stamped_idx, by, min, hidden) {
            Some(n) => match out.proven.iter_mut().find(|(p, _)| *p == n) {
                Some((_, quotes)) => quotes.push(quote.text.clone()),
                None => out.proven.push((n, vec![quote.text.clone()])),
            },
            None if quote.his && (naming || distinct(&quote.text, min)) => {
                out.missing.push((format!("\"{}\"", quote.text), record.nearest(&quote.text, by.1)));
            }
            None => {}
        }
    }
    out
}

/// The record id of what he typed in his console, by the chat row it became.
pub fn record_id(place: &str) -> String {
    let hash = fleetd_infra::crypto::sha256_hex(format!("console\0{place}").as_bytes());
    format!("{}-{}-{}-{}-{}", &hash[..8], &hash[8..12], &hash[12..16], &hash[16..20], &hash[20..32])
}

/// The record of his words, where only the settings are at hand.
fn record_file(settings: &Settings) -> PathBuf {
    let raw = settings.foreign(fleetd_infra::ownerwords::RECORD_KEY);
    fleetd_infra::ownerwords::record_path(settings.root(), raw.as_ref().and_then(Value::as_str), None)
}

/// The start of the record id of `row`, a chat row he typed in his signed-in console: the record holds that very row, with these
/// words, from a signed-in device of his, and it stands. The row's own origin proves nothing; a record that does not read, neither.
pub(crate) fn typed_record(settings: &Settings, row: &Row) -> Option<String> {
    let word = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if word("origin") != Some("web") {
        return None;
    }
    typed_at(settings, word("id")?, word("text")?, None)
}

/// The start of the id of the record that he typed `text` on a signed-in device of his as the chat row `place`, and in `room`
/// where one is given.
pub(crate) fn typed_at(settings: &Settings, place: &str, text: &str, room: Option<&str>) -> Option<String> {
    let path = record_file(settings);
    let (prompts, id) = (owner_prompts(&path).ok()?, record_id(place));
    let his = prompts.named(&id).into_iter().map(|n| &prompts.at(n).row)
        .any(|p| p.there.is_none() && p.console.as_deref().is_some_and(|there| room.is_none_or(|room| room == there)) && p.place == place && p.not_his.is_none() && p.text == text);
    (his && !withdrawn(&path).ok()?(&id)).then(|| id.chars().take(ID_SHOWN).collect())
}

/// What [`dm_with_did`] writes around the record's id: after fleet's sentence when his words stand in it, else before it.
const SAID_AFTER: &str = " (typed on his signed-in device, record ";
const SAID_BEFORE: &str = "The owner typed this on his signed-in device (record ";

/// What he did on a card on a signed-in device of his.
#[derive(Clone, Copy)]
pub(crate) enum Did<'a> {
    /// The words he typed for the press.
    Typed(&'a str),
    /// The card and the option he pressed, no word typed. It is kept apart from the record of his words: a button's words are
    /// none of his, so no quote, order or grant finds one there.
    Pressed(&'a str),
}

impl Did<'_> {
    /// The id of its record: it holds the lane, the time, fleet's whole sentence and what he did, so it stands for that one row
    /// and for no other text.
    fn record_id(self, room: &str, ts: &str, sent: &str) -> String {
        match self {
            Did::Typed(words) => record_id(&format!("card\0{room}\0{ts}\0{sent}\0{words}")),
            Did::Pressed(what) => record_id(&format!("press\0{room}\0{ts}\0{sent}\0{what}")),
        }
    }
}

/// The header of `row`, fleet's row about his press on a card ([`dm_with_did`]), when a record proves it: the record must name
/// this very row, and its own id must come out of the row's lane, time and whole text. A row a seat signed is never one, nor is
/// one whose text differs by a letter, whatever name and id it carries. Nor one a `reader` other than the record's `to`
/// is woken with: a copy in another agent's lane or a room is byte for byte the same.
pub(crate) fn card_header(settings: &Settings, row: &Row, reader: &[String]) -> Option<String> {
    let word = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let owners = crate::postop::owner_names(settings);
    if row.contains_key("ksig") || !crate::needs_act::bears_owner_name(row, &owners) {
        return None;
    }
    let (place, ts, text) = (word("id")?, word("ts")?, word("text")?);
    let short = |id: &str| id.chars().take(ID_SHOWN).collect::<String>();
    let typed = |p: &OwnerRow, room: &str| {
        let (words, shown, (act, body)) = (p.text.as_str(), short(&p.id), act_apart(text));
        let sent = match text.strip_suffix(&format!("{SAID_AFTER}{shown})")) {
            Some(sent) => sent.to_owned(),
            None => format!("{act}{}", body.strip_prefix(&format!("{SAID_BEFORE}{shown}): \"{words}\"\n"))?),
        };
        (p.id == Did::Typed(words).record_id(room, ts, &sent)).then(|| format!("{}{shown}) ", crate::names::CARD_HEADER))
    };
    let pressed = |p: &OwnerRow, room: &str| {
        (p.id == Did::Pressed(&p.text).record_id(room, ts, text)).then(|| format!("{}{}) ", crate::names::PRESS_HEADER, short(&p.id)))
    };
    let find = |path: &Path, proves: &dyn Fn(&OwnerRow, &str) -> Option<String>| {
        let (prompts, gone) = (owner_prompts(path).ok()?, withdrawn(path).ok()?);
        prompts.named(place).into_iter().map(|n| &prompts.at(n).row)
            .filter(|p| p.place == place && p.there.is_none() && p.not_his.is_none() && his_alone(p, &owners) && !gone(&p.id))
            .filter(|p| reader.is_empty() || p.to.as_deref().is_some_and(|to| crate::names::names_match(to, reader)))
            .find_map(|p| proves(p, p.console.as_deref()?))
    };
    let words = record_file(settings);
    find(&words, &typed).or_else(|| find(&fleetd_infra::ownerwords::presses_path(&words), &pressed))
}

/// A leading [ACT] tag, and the text after it.
fn act_apart(text: &str) -> (&str, &str) {
    text.strip_prefix("[ACT] ").map_or(("", text), |rest| ("[ACT] ", rest))
}

/// For each chat row id, the device its console message was sent from, by the name his network gave it, or "the computer fleet runs on".
/// None: he did not send it in his console, or the record is older than the name. For his own page only.
pub fn sent_from(settings: &Settings, ids: &[&str]) -> Vec<Option<String>> {
    let Ok(prompts) = owner_prompts(&record_file(settings)) else { return vec![None; ids.len()] };
    let of = |place: &str| prompts.named(&record_id(place)).into_iter().map(|n| &prompts.at(n).row).find(|p| p.console.is_some() && p.place == place)?.device.clone();
    ids.iter().map(|id| of(id)).collect()
}

/// Strip a trailing delivery/doorbell cut suffix (`… [fleet chat read --id ...]` or ` (cut, N more chars...)`)
/// so a full or cut `<output-file>` line matches the owner record's text prefix cleanly.
fn strip_cut_tail(s: &str) -> &str {
    let s = s.trim_end();
    for marker in ["\u{2026} [fleet chat read --id ", "\u{2026} [fab chat read --id "] {
        if s.ends_with(']') {
            if let Some(at) = s.rfind(marker) {
                return s[..at].trim_end();
            }
        }
    }
    if s.ends_with(')') {
        if let Some(at) = s.rfind(" (cut, ") {
            let inner = &s[at + 7..s.len() - 1];
            let digits = inner.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 && inner[digits..].starts_with(" more chars") {
                return s[..at].trim_end();
            }
        }
    }
    s
}

pub fn wake_whole(settings: &Settings, short_id: &str, seen_prefix: &str, seat: Option<&str>) -> Option<(String, String)> {
    if short_id.len() < ID_SHOWN || !short_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // Where he wrote it stands behind his words (`render::shared_note`) and is none of them.
    let seen_prefix = seen_prefix.rfind(crate::render::SHARED_NOTE).map_or(seen_prefix, |at| &seen_prefix[..at]);
    let trimmed = strip_cut_tail(crate::doorbell::strip_tail(seen_prefix));
    let visible = trimmed
        .split_once(", named past the cut: ")
        .filter(|(lead, _)| lead.starts_with('@') && !lead.chars().any(char::is_whitespace))
        .map_or(trimmed, |(_, rest)| rest)
        .trim_end_matches('\u{fffd}')
        .trim_end();
    if visible.is_empty() {
        return None;
    }
    let path = record_file(settings);
    let prompts = owner_prompts(&path).ok()?;
    let gone = withdrawn(&path).ok()?;
    let mut hits = prompts
        .named(short_id)
        .into_iter()
        .map(|n| &prompts.at(n).row)
        .filter(|p| p.console.is_some() && p.there.is_none() && p.not_his.is_none() && !gone(&p.id));
    let row = hits.next()?;
    if hits.any(|other| other.id != row.id) {
        return None;
    }
    if row.private {
        let to = row.to.as_deref()?;
        let caller = seat.filter(|s| !s.is_empty())?;
        if !crate::names::recipient_matches(to, caller) {
            return None;
        }
    }
    if !crate::names::one_line(&row.text).starts_with(visible) {
        return None;
    }
    let shown = crate::names::row_text(&row.text, Some(&row.place), crate::wake::owner_row_bytes(settings));
    Some((owner_label(settings), shown))
}

/// Take back the record of a message that was not written after all.
pub(crate) fn withdraw_typed(store: &ChatStore, settings: &Settings, place: &str, from: &Sender) -> Result<(), String> {
    let record = crate::ackop::owner_record_path(store, settings);
    withdraw_id(&if from.is_his() { record } else { people_path(&record) }, &record_id(place))
}

/// A role as every record and the list of people say it.
pub fn role_word(role: Role) -> &'static str { match role { Role::Owner => "owner", Role::Admin => "admin", Role::Member => "member", Role::Viewer => "viewer" } }

/// The role of a word; None for any other word.
pub fn role_of(word: &str) -> Option<Role> { [Role::Owner, Role::Admin, Role::Member, Role::Viewer].into_iter().find(|role| role_word(*role) == word) }

/// Who a person is, as every record says it (`ownerwords::of_another`).
pub fn person(who: &Person) -> Value {
    // The owner of a project on this Fleet's own list is not the owner of the computer, and never reads as him.
    let by = match who.by { By::Local => "local", By::LocalProject { .. } => "local_project", By::Linked { .. } => "linked" };
    json!({"id": who.id, "name": who.name, "role": role_word(who.role), "by": by})
}

/// A console row of the record with who wrote it, and the project he holds his role in, when that is not the owner; the owner's
/// own rows say nothing of it, as before there was anybody else.
fn signed(mut row: Value, from: &Sender) -> Value {
    if from.is_his() { return row; }
    row["person"] = person(&from.who);
    if let By::Linked { project, .. } | By::LocalProject { project, .. } = &from.who.by { row["project"] = json!(project); }
    row
}

fn withdraw_id(record: &Path, id: &str) -> Result<(), String> {
    let path = fleetd_infra::ownerwords::withdrawn_path(record);
    let line = json!({"act": "withdraw", "id": id, "by": "console", "at": crate::store::now_ts(), "because": "the message was not written"});
    fleetd_infra::ownerwords::append_rows(&path, &[line]).map(|_| ())
}

/// Keep what he typed in his signed-in console, or said by phone, as the record keeps a prompt: `text` as it came, the chat `row` it became,
/// the seat it was sent `to`, and where it was sent `from`, which decides whether it proves him (`ownerwords::attributed`); the
/// device's name proves nothing. The id is the row's own hashed, so an ack of the chat row never reads as a close of a directive, and the row kept twice is one: false when it was there. `seat` stays null: it was typed at no pane.
pub fn keep_typed(store: &ChatStore, settings: &Settings, row: &ChatRow, room: &str, text: &str, typed: &crate::post::Typed) -> Result<bool, String> {
    let place = row.id.as_deref().ok_or("the posted row has no id")?;
    let row = signed(json!({"id": record_id(place), "at": row.ts, "session": null, "seat": null, "to": typed.to, "speaker": row.from.to_lowercase(),
                     "speaker_by": "console", "device": typed.from.from.word(), "device_name": typed.from.name,
                     "place": {"room": room, "record": place}, "text": text}), &typed.from);
    let kept = keep_row(&crate::ackop::owner_record_path(store, settings), &row)?;
    if kept && typed.from.is_his() { he_wrote(store, &row); }
    Ok(kept)
}

pub fn keep_window(store: &ChatStore, settings: &Settings, to: &str, owner: &str, text: &str, from: &Sender) -> Result<(), String> {
    let (room, ts) = (crate::store::dm_room(to), crate::store::now_ts());
    let id = record_id(&format!("window/{to}/{ts}/{text}"));
    let row = signed(json!({"id": id, "at": ts, "session": null, "seat": null, "to": to, "speaker": owner.to_lowercase(), "speaker_by": "console",
                     "device": from.from.word(), "device_name": from.name, "place": {"room": room, "record": id}, "text": text}), from);
    if keep_row(&crate::ackop::owner_record_path(store, settings), &row)? { he_wrote(store, &row); }
    Ok(())
}

/// What he typed at a joined home, which said so once more after the turn it opened had begun (`outside::prove`).
pub struct TypedThere<'a> {
    /// The home as its address names it, its project, and his account there, message and way (`page` or `discord`).
    pub home: &'a str,
    pub project: &'a str,
    pub account: &'a str,
    pub event: &'a str,
    pub way: &'a str,
    /// The second he asked, the room here with the row that asks for him, and the agent it asks.
    pub since: i64,
    pub room: &'a str,
    pub row: &'a str,
    pub to: &'a str,
    pub text: &'a str,
}

/// Keep it as [`keep_typed`] keeps what he typed here, once for one row, with where he typed it
/// (`fleetd_infra::ownerwords::typed_there`). The row itself stays another home's words.
pub fn keep_typed_there(store: &ChatStore, said: &TypedThere<'_>) -> Result<bool, String> {
    let settings = store.settings();
    let owner = owner_label(&settings).to_lowercase();
    let row = json!({"id": record_id(said.row), "at": fleetd_infra::time::epoch_ts(said.since), "session": null, "seat": null, "to": said.to,
                     "speaker": if owner == "the owner" { "owner" } else { &owner }, "speaker_by": "linked", "person": {"id": said.account, "name": owner, "role": "owner", "by": "linked"},
                     "there": {"home": said.home, "project": said.project, "account": said.account, "way": said.way, "event": said.event},
                     "place": {"room": said.room, "record": said.row}, "text": said.text});
    if row.as_object().and_then(fleetd_infra::ownerwords::typed_there).is_none() { return Err("the home did not say all of where he typed it".into()); }
    let kept = keep_row(&crate::ackop::owner_record_path(store, &settings), &row)?;
    if kept { he_wrote(store, &row); }
    Ok(kept)
}

/// Write one row of the record, another person's into the file beside it; false when its id stands there.
pub fn keep_row(record: &Path, kept: &Value) -> Result<bool, String> {
    let another = kept.as_object().is_none_or(|row| fleetd_infra::ownerwords::of_another(row) && fleetd_infra::ownerwords::typed_there(row).is_none());
    let people = another.then(|| people_path(record));
    let record = people.as_deref().unwrap_or(record);
    let id = kept["id"].as_str().unwrap_or_default();
    let dir = record.parent().ok_or("the record has no folder")?;
    fleetd_infra::fs::create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let guard = LockGuard::dir_until(dir, Instant::now() + LOCK_WAIT, LOCK_STEP).map_err(|e| format!("{} stayed locked: {e}", dir.display()))?;
    if record.try_exists().map_err(|e| format!("{}: {e}", record.display()))? && !owner_matches(record, id, None)?.is_empty() {
        fleetd_infra::ownerwords::sync_existing(record)?;
        return Ok(false);
    }
    fleetd_infra::ownerwords::append_rows(record, std::slice::from_ref(kept))?;
    drop(guard);
    Ok(true)
}

/// What follows from a word of his, after it is kept (`ownerrelay::he_wrote`).
fn he_wrote(store: &ChatStore, kept: &Value) {
    if let Some(Err(why)) = kept.as_object().map(|row| crate::ownerrelay::he_wrote(store, row, fleetd_infra::time::now_epoch())) {
        eprintln!("chat: {why}");
    }
}

/// Tell seat `to` in fleet's `text` what he did to a card on a signed-in device of his. The record of it is written before the
/// row, so whoever is woken by the row finds it: the words he typed go into the record of his words alone, and the row names
/// that record; a press with no word typed goes into the file of his presses, and the row says what it always said. The row is
/// fleet's sentence and never reads as his typed message; [`card_header`] tells its reader whose press it is.
/// -> the row's id, and the record's.
pub(crate) fn dm_with_did(store: &ChatStore, to: &str, owner: &str, text: &str, from: &Sender, did: Did<'_>, before: &mut crate::owner_cards::BeforeVerdict<'_>) -> Result<(String, String), String> {
    let settings = store.settings();
    let (room, ts) = (store.resolve_dm_target(&crate::store::dm_room(to)).map_err(|e| e.to_string())?, crate::store::now_ts());
    let id = did.record_id(&room, &ts, text);
    let shown: String = id.chars().take(ID_SHOWN).collect();
    let words = crate::ackop::owner_record_path(store, &settings);
    let (record, what, text) = match did {
        Did::Typed(said) => {
            let (act, body) = act_apart(text);
            let text = if body.contains(said) { format!("{act}{body}{SAID_AFTER}{shown})") }
                else { format!("{act}{SAID_BEFORE}{shown}): \"{said}\"\n{body}") };
            (words, said, text)
        }
        Did::Pressed(what) => (fleetd_infra::ownerwords::presses_path(&words), what, text.to_owned()),
    };
    // The row's id stands before the row does, so the record names the row he can open.
    let place = crate::post::keyed_id_for_room(&room, owner.trim(), &id);
    let row = json!({"id": id, "at": ts, "session": null, "seat": null, "to": to, "speaker": owner.to_lowercase(), "speaker_by": "console",
                     "device": from.from.word(), "device_name": from.name, "place": {"room": room, "record": place}, "text": what});
    let kept = keep_row(&record, &row)?;
    if kept && matches!(did, Did::Typed(_)) { he_wrote(store, &row); }
    let opts = crate::post::PostOptions { ts_override: Some(ts), row_key: Some(id.clone()), ..Default::default() };
    let sent = crate::post::dm_before(store, to, owner, &text, &opts, |row| {
        if row.id.as_deref() != Some(&place) {
            return Err(crate::error::ChatError::Conflict("the card recipient changed lanes".into()));
        }
        before(row, matches!(did, Did::Typed(_)).then_some(id.as_str()))
    }).map(|(_, row)| row.id.unwrap_or_default()).map_err(|e| e.to_string());
    // A failed journal ACK can follow a complete, already visible DM. Withdraw
    // its proof only on confirmed absence, never on an unreadable lane.
    if kept && sent.is_err() && matches!(crate::span_index::has_row_id_fast(store, &room, &place), Ok(false)) {
        if let Err(why) = withdraw_id(&record, &id) {
            eprintln!("chat: the row about {shown} was not written, and its record still stands: {why}");
        }
    }
    sent.map(|row| (row, id))
}

fn min_chars(_settings: &Settings) -> usize {
    QUOTE_MIN_CHARS
}

/// The ids to stamp on a row `sender` posts at `ts`.
pub(crate) fn links(store: &ChatStore, settings: &Settings, sender: &str, ts: &str, text: &str, read_any_lane: bool) -> Vec<String> {
    let Some(said) = said(text, settings) else { return Vec::new() };
    let Ok(record) = OwnerWords::open(store, settings) else { return Vec::new() };
    let my_lanes = crate::readop::own_dm_lanes(store, sender);
    let may = |room: &str| read_any_lane || crate::readop::dm_lane_allowed_for(store, &my_lanes, room);
    let hidden = |n: usize| held_back(record.at(n), &may);
    let found = find_all(&said, &record, &[], (sender, stamp_s(ts)), min_chars(settings), &hidden);
    found.proven.iter().take(LINKS_MAX).map(|(n, _)| record.at(*n).row.id.clone()).collect()
}

/// Why a commit's [`FIELD`] may not stand: it is ids of prompts before this row, each explicitly named or matched under the same rules as `links`.
pub(crate) fn refusal(store: &ChatStore, settings: &Settings, field: &Value, sender: &str, ts: &str, text: &str) -> Option<String> {
    let bad = || Some(format!("chat.post: {FIELD} names only prompts of the owner this row quotes"));
    let ids: Option<Vec<&str>> = field.as_array().filter(|a| (1..=LINKS_MAX).contains(&a.len())).and_then(|a| a.iter().map(Value::as_str).collect());
    let (Some(ids), Some(said)) = (ids, said(text, settings)) else { return bad() };
    let record = match OwnerWords::open(store, settings) {
        Ok(r) => r,
        Err(why) => return Some(format!("chat.post: {FIELD} is not proven ({why})")),
    };
    let by = (sender, stamp_s(ts));
    let min = min_chars(settings);
    let stands = |id: &&str| {
        record.standing(record.prompts.named(id)).into_iter().map(|n| record.at(n)).any(|p| {
            p.row.id == **id
                && OwnerWords::before(p, by.1)
                && (said.named.iter().any(|w| record.named(w).is_some_and(|n| record.at(n).row.id == p.row.id))
                    || said.quotes.iter().any(|q| record.matches_unlinked(p, &q.text, by, min)))
        })
    };
    if ids.iter().all(stands) { None } else { bad() }
}

/// The last line he typed to a seat.
pub(crate) struct Typed {
    /// Its stamp to the millisecond, which a copy of the prompt in the record keeps.
    pub(crate) stamp: String,
    /// In seconds.
    pub(crate) at: i64,
    /// What he typed, without what he pasted.
    pub(crate) text: String,
}

/// The last line he alone typed to `seat`: at its pane in `session` (any session, when None), or to it from his console
/// within the last day. None when the record holds none; an Err when the record does not read.
pub(crate) fn last_typed(store: &ChatStore, settings: &Settings, seat: &str, session: Option<&str>, now: i64) -> Result<Option<Typed>, String> {
    if crate::ackop::owner_record_path(store, settings).symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let record = OwnerWords::open(store, settings)?;
    let here = |p: &OwnerPrompt| match &p.row.session {
        Some(own) => p.row.is_typed_at(seat, &record.acts) && session.is_none_or(|s| s == own),
        None => p.row.to.is_some() && p.row.is_typed_at(seat, &record.acts) && p.at.is_some_and(|at| now - at <= SHORT_WINDOW_S),
    };
    let his = (0..record.prompts.len()).filter(|n| {
        let p = record.at(*n);
        here(p) && p.row.not_his.is_none() && his_alone(&p.row, &record.owners) && !(record.gone)(&p.row.id)
    });
    let last = his.filter_map(|n| Some((record.at(n).at?, n))).max();
    Ok(last.map(|(at, n)| {
        let row = &record.at(n).row;
        let typed = strip_pasted(&row.text);
        let text = if typed.trim().is_empty() { &row.text } else { &typed };
        Typed { stamp: row.at.clone(), at, text: text.trim().to_string() }
    }))
}

/// The shortest start of a record id a row may name one by.
const ID_LEAST: usize = 8;

/// Why a row that passes on an order as his may not go to a seat of another project: it names no record of his.
pub(crate) fn relay_refusal(store: &ChatStore, settings: &Settings, sender: &str, row: &serde_json::Map<String, Value>, room: &str) -> Option<String> {
    let word = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let names = crate::postop::owner_names(settings);
    if row.contains_key("relay_owner") || row.contains_key("foreign") || names.contains(&sender.to_lowercase()) {
        return None;
    }
    let text = word("text")?;
    let sentence = crate::ownerorder::relayed(text, &names, word("dm").is_some())?;
    let project = |seat: &str| crate::roster::register_record(store, seat)?.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned);
    let own = project(sender)?;
    let mut to: Vec<String> = word("dm").map(str::to_owned).into_iter().collect();
    to.extend(row.get("addressees").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("canonical").and_then(Value::as_str)).map(str::to_owned));
    to.extend(word("rfrom").map(str::to_owned));
    to.extend(crate::restroute::pair_partner(store, settings, room, sender));
    let (reader, theirs) = to.into_iter().find_map(|seat| project(&seat).filter(|p| *p != own).map(|p| (seat, p)))?;
    let why = match carries(store, settings, sender, word("ts").unwrap_or(""), text) {
        Ok(true) => return None,
        Ok(false) => "and names no record of it".to_string(),
        Err(why) => format!("and his record does not read ({why})"),
    };
    Some(format!(
        "fleet chat: this row passes on an order as the owner's word to {reader} of project {theirs} {why}. Nothing was sent.\n  The sentence: \"{}\"\n  \
         Name his row id in the row (`record <id>`, the id `fleet chat read --id` and the quote check show), or say it in your own name.",
        launder(&excerpt(&sentence, 0, SENTENCE_CHARS))
    ))
}

/// How much of the sentence a refusal repeats.
const SENTENCE_CHARS: usize = 160;

/// The words of `low` that can be the start of a record id.
fn ids_in(low: &str) -> impl Iterator<Item = &str> {
    low.split(|c: char| !c.is_alphanumeric() && c != '-').map(|w| w.trim_matches('-'))
        .filter(|w| w.len() >= ID_LEAST && w.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

/// The start of the id of the record `row`, a seat's, quotes him from. Stricter than [`carries`], since a reader is told it was
/// checked: each quote the row gives him stands in a prompt he alone typed before it, as one or more whole sentences of it (a
/// cut from inside a sentence may leave out his condition; it keeps the plain header and travels with the row to be read), and
/// each record the row names holds one of them. The search was done once, at the post: only the prompts linked there
/// ([`FIELD`]) are looked at, and none for a row without a link.
pub(crate) fn quoted_record(settings: &Settings, row: &Row) -> Option<String> {
    let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
    let links = row.get(FIELD).and_then(Value::as_array).filter(|_| !row.contains_key("foreign"))?;
    let said = said(word("text"), settings).filter(|s| !s.dropped)?;
    let record = OwnerWords::open_at(&record_file(settings), settings).ok()?;
    if record.owners.contains(&word("from").to_lowercase()) {
        return None;
    }
    let (by, min) = ((word("from"), stamp_s(word("ts"))), min_chars(settings));
    let mut his: Vec<usize> = links.iter().filter_map(|id| record.named(id.as_str()?))
        .filter(|n| OwnerWords::before(record.at(*n), by.1) && his_alone(&record.at(*n).row, &record.owners)).collect();
    let mut named: Vec<usize> = said.named.iter().map(|w| record.named(w)).collect::<Option<_>>()?;
    named.extend(ids_in(&word("text").to_lowercase()).filter_map(|w| record.named(w)));
    his.sort_by_key(|n| !named.contains(n));
    let mut held: Vec<usize> = Vec::new();
    for q in &said.quotes {
        let whole = |p: &OwnerPrompt| cut_of(p, &q.text) != Cut::Within;
        let stands = |n: usize| (named.contains(&n) && record.at(n).holds(&q.text, min)) || record.matches_unlinked(record.at(n), &q.text, by, min);
        match his.iter().copied().find(|n| stands(*n) && whole(record.at(*n))) {
            Some(n) if q.his || named.contains(&n) => held.push(n),
            None if q.his => return None,
            _ => {}
        }
    }
    named.iter().all(|n| held.contains(n)).then_some(())?;
    held.first().map(|n| record.at(*n).short())
}

/// Whether `text` names, or quotes, a prompt he alone typed before it.
fn carries(store: &ChatStore, settings: &Settings, sender: &str, ts: &str, text: &str) -> Result<bool, String> {
    let record = OwnerWords::open(store, settings)?;
    let by = (sender, stamp_s(ts));
    let his = |n: usize| OwnerWords::before(record.at(n), by.1) && his_alone(&record.at(n).row, &record.owners);
    if ids_in(&text.to_lowercase()).any(|w| record.named(w).is_some_and(his)) {
        return Ok(true);
    }
    let quoted = said(text, settings).map(|said| find_all(&said, &record, &[], by, min_chars(settings), &|_| false));
    Ok(quoted.is_some_and(|found| found.proven.iter().any(|(n, _)| his(*n))))
}

/// Whether `p`'s words are held back from a reader `may` does not admit to its lane: a private message he typed in his
/// console (`ownerwords::private`), which only its seat and `chat.read_any_lane` holders read. `shown` prints by this
/// rule, and `links` hides by it so a prepare cannot be asked whether a phrase stands in one.
fn held_back(p: &OwnerPrompt, may: &dyn Fn(&str) -> bool) -> bool {
    p.row.private && !p.row.console.as_deref().is_some_and(may)
}

/// The proof `fleet chat read --id` prints under a row that quotes him: per prompt who typed it, when, his words, and what
/// he was answering; per quote no prompt of his holds, that there is no record. None for a row that does not quote him.
/// Of a private message a reader who `may` not read its lane is told that it matches, and none of its words.
pub(crate) fn shown(store: &ChatStore, settings: &Settings, row: &Row, may: &dyn Fn(&str) -> bool) -> Option<String> {
    let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
    let said = said(word("text"), settings)?;
    let min = min_chars(settings);
    let record = match OwnerWords::open(store, settings) {
        Ok(r) => r,
        Err(why) => {
            let asks = !said.named.is_empty() || said.quotes.iter().any(|q| q.his && distinct(&q.text, min));
            return asks.then(|| format!("  UNKNOWN whether these are the owner's words: {}", launder(&why)));
        }
    };
    let stamped: Vec<&str> = row.get(FIELD).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let found = find_all(&said, &record, &stamped, (word("from"), stamp_s(word("ts"))), min, &|_| false);
    let mut lines: Vec<String> = Vec::new();
    for (n, quotes) in found.proven.iter().take(LINKS_MAX) {
        let p = record.at(*n);
        let at = minute(&p.row.at);
        let heard = p.row.phoned.then(|| fleetd_infra::ownerwords::heard_by_phone(&p.short()));
        if held_back(p, may) {
            let much = match quotes.iter().map(|q| cut_of(p, q)).next() {
                None => "this names",
                Some(Cut::Whole) => "the quote is the whole of",
                Some(_) => "the quote is a part of",
            };
            if let Some(heard) = heard {
                lines.push(launder(&format!("  {heard}: {much} what {} said there, {at}; its words are not shown here", owner_label(settings))));
                continue;
            }
            let doubt = p.row.not_his.map_or(String::new(), |by| format!(", NOT proven as his: sent in the console by {by}"));
            lines.push(launder(&format!("  {much} a private message of {}, {at}, record {}{doubt}; its words are not shown here", owner_label(settings), p.short())));
            continue;
        }
        let head = |cut: &Cut| heard.as_ref().map_or_else(|| format!("{}, {at}, record {}", typed_by(&p.row, cut, settings), p.short()), |heard| format!("{heard}, {at}"));
        // Whole and cut quotes of one prompt are said apart, so a cut one casts no doubt on a whole one beside it.
        for cut in [Cut::Whole, Cut::Sentences, Cut::Within] {
            let these: Vec<String> = quotes.iter().filter(|q| cut_of(p, q) == cut).map(|q| format!("\"{q}\"")).collect();
            if !these.is_empty() {
                lines.push(launder(&format!("  {}: {}", head(&cut), these.join("; "))));
            }
        }
        if quotes.is_empty() {
            lines.push(launder(&format!("  {}", head(&Cut::Whole))));
        }
        lines.push(p.shown(quotes.first().and_then(|q| find_span(&p.low, q)).unwrap_or(0), settings));
        let before = crate::ownerasked::asked(&p.row, quotes);
        if let Some(before) = &before {
            let at = minute(&before.at);
            lines.push(if !clean(&before.message, settings) {
                "    what was said there before it holds what looks like a secret, so it is not shown".to_string()
            } else {
                let head = if before.numbered { "the question he answered" } else { "said there just before" };
                format!("    {head}, {at}: \"{}\"", launder(&excerpt(&fold(&before.part), 0, PROMPT_CHARS)))
            });
        }
        if let Some(to) = &p.row.console {
            let to = p.row.to.as_ref().map_or_else(|| format!("in {to}"), |seat| format!("to {seat}"));
            let at = p.row.there.as_ref().map(|home| format!("typed at {home}, signed in there"));
            let how = if p.row.phoned { "said by phone" } else { at.as_deref().unwrap_or("typed in the signed-in console") };
            lines.push(launder(&format!("    {how}, {to}: fleet chat read --id {}", p.row.place)));
        }
        if let Some(session) = &p.row.session {
            let more = if before.is_some() { "the talk around it" } else { "what he was answering is not read here; look back for it" };
            lines.push(launder(&format!("    a yes to one of a kind covers the next of that kind (only money, logins, a public post or release beyond his standing words, and deleting what cannot come back are still asked); {more}: cv show {session} --around {} --context {AROUND}", p.row.place)));
        }
    }
    let missing: BTreeSet<&(String, Option<usize>)> = found.missing.iter().collect();
    fn distinct_quote(what: &str, min: usize) -> Option<&str> {
        what.strip_prefix('"')?.strip_suffix('"').filter(|q| distinct(q, min))
    }
    let answered = if missing.iter().take(LINKS_MAX).any(|(what, _)| distinct_quote(what, min).is_some()) {
        record.answered(stamp_s(word("ts")))
    } else {
        Vec::new()
    };
    for (what, near) in missing.iter().take(LINKS_MAX) {
        // A row that says what he said yes to quotes the question: those are the seat's words, and his answer stands beside them.
        let asked = distinct_quote(what, min).and_then(|quote| {
            answered.iter().find(|(n, a)| {
                !held_back(record.at(*n), may) && clean(&a.message, settings) && find_span(&lower_in_place(&fold(&a.part)), quote).is_some()
            })
        });
        if let Some((n, a)) = asked {
            let p = record.at(*n);
            lines.push(launder(&format!("  the question he answered, not his words: {what}, asked {}; his answer, {}, record {}", minute(&a.at), minute(&p.row.at), p.short())));
            lines.push(p.shown(0, settings));
            continue;
        }
        match near.map(|n| record.at(n)) {
            Some(p) if held_back(p, may) => {
                lines.push(launder(&format!("  not word for word: {what}; nearest is a private message, {}, {}, not shown here", p.short(), minute(&p.row.at))));
            }
            Some(p) => {
                lines.push(launder(&format!("  not word for word: {what}; nearest prompt {}, {}, {}", p.short(), typist(&p.row, settings).0, minute(&p.row.at))));
                lines.push(p.shown(0, settings));
            }
            None => lines.push(launder(&format!("  no record: {what} is in no prompt of the owner's before this row"))),
        }
    }
    if missing.len() > LINKS_MAX {
        lines.push(format!("  no record: {} more", missing.len() - LINKS_MAX));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// A stamp to its minute, as a reader sees it.
pub(crate) fn minute(at: &str) -> String {
    let at: String = at.chars().take(TO_THE_MINUTE).map(|c| if c == 'T' { ' ' } else { c }).collect();
    if at.is_empty() { "no time recorded".to_string() } else { format!("{at}Z") }
}

/// Nothing in it looks like a secret.
pub(crate) fn clean(text: &str, settings: &Settings) -> bool {
    let (env, secrets, labels) = crate::outboundguard::scan(text, Some(settings));
    env.is_empty() && secrets.is_empty() && labels.is_empty()
}

pub(crate) fn owner_label(settings: &Settings) -> String {
    settings.words("chat.owner_names").into_iter().find(|n| !n.trim().is_empty()).unwrap_or_else(|| "the owner".to_string())
}

/// Every speaker the record names is one of the owner's names (a row with no speaker is not his alone).
fn his_alone(row: &OwnerRow, owners: &[String]) -> bool {
    names_him(&row.speakers, owners)
}

/// Every name among a row's `speakers` is his (a row with none is not his alone).
pub(crate) fn names_him(speakers: &[String], owners: &[String]) -> bool {
    !speakers.is_empty()
        && speakers.iter().all(|s| {
            let low = s.to_lowercase();
            matches!(low.as_str(), "owner" | "default") || owners.contains(&low)
        })
}

/// Who typed a prompt, and whether the record says it was him alone: another person at his pane, or no speaker, is said as it is.
fn typist(row: &OwnerRow, settings: &Settings) -> (String, bool) {
    if row.phoned {
        ("heard by phone, not typed".to_string(), false)
    } else if row.speakers.is_empty() {
        ("unknown speaker".to_string(), false)
    } else if his_alone(row, &crate::postop::owner_names(settings)) {
        (owner_label(settings), true)
    } else {
        (row.speakers.join(", "), false)
    }
}

/// How much of what he typed a quote holds.
#[derive(PartialEq)]
enum Cut {
    /// The whole prompt.
    Whole,
    /// Whole sentences out of a longer prompt.
    Sentences,
    /// Words from inside a sentence: what stood around them may turn them ("do not" before a "delete").
    Within,
}

/// A text's sentences, folded and lowered, without their edge punctuation. A stop, a blank line or a list mark ends one; a
/// lone line break does not, since he wraps lines and leaves stops out.
fn sentences(text: &str) -> Vec<String> {
    static RX: OnceLock<Regex> = OnceLock::new();
    let stop = RX.get_or_init(|| python(r"[.!?]+(?:\s|$)|\n[ \t]*\n|\n[ \t]*(?:\d{1,2}[.)]|[-*])\s").expect("a fixed pattern compiles"));
    stop.split(text).map(edged).filter(|s| !s.is_empty()).collect()
}

/// Folded and lowered, without the punctuation at its edges.
pub(crate) fn edged(text: &str) -> String {
    lower_in_place(&fold(text)).trim_matches(|c: char| !c.is_alphanumeric()).to_string()
}

fn cut_of(p: &OwnerPrompt, quote: &str) -> Cut {
    if edged(&p.low) == edged(quote) {
        return Cut::Whole;
    }
    let want = sentences(quote);
    let left_out = quote.contains("...") || quote.contains('\u{2026}');
    let text = strip_pasted(&p.row.text);
    // "Do not:" on a line of its own turns every item under it.
    let led = text.lines().any(|l| l.trim_end().ends_with(':'));
    if !left_out && !led && !want.is_empty() && sentences(&text).windows(want.len()).any(|w| w == want) {
        Cut::Sentences
    } else {
        Cut::Within
    }
}

/// The speaker of a record that is a seat's first turn at a relaunch: an agent composed it, whoever's pane it stands in.
const FIRST_TURN: &str = "first-turn";

/// What a quote found in a prompt proves: his words are said as his, whole or cut; another person at his pane, an agent's
/// first turn, or a row older than the speaker field, is said as it is.
fn typed_by(row: &OwnerRow, cut: &Cut, settings: &Settings) -> String {
    let owner = owner_label(settings);
    if row.speakers.is_empty() {
        return format!("UNKNOWN who typed at {owner}'s pane (the record is older than its speaker field)");
    }
    match typist(row, settings) {
        (_, true) => match cut {
            Cut::Whole => format!("proven: {owner}"),
            Cut::Sentences => format!("{owner}'s own words, a whole sentence of his prompt"),
            Cut::Within => format!("{owner}'s own words, cut from inside a sentence: read it whole below"),
        },
        (_, false) if row.speakers.iter().any(|s| s == FIRST_TURN) => {
            format!("NOT {owner}'s words: the first turn an agent wrote for a relaunched seat")
        }
        (other, false) => format!("NOT proven as {owner}'s: {} by {other}", if row.console.is_some() { "sent in the console" } else { "typed at the pane" }),
    }
}
