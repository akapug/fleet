//! Who has read a commit, and whether that is enough for its author's change.
//!
//! One seat of another family than the author's is. Where nobody knows the author's family any reader can be of that very
//! family, so two are needed, of two families that are known: one of them is another one then, whatever the author is. A
//! project's row can name the family of such an author ([crate::kinds::Project::families]), and then he is like everybody else.

use crate::desk::seat_of;
use crate::kinds::{Change, ChangeId, Oid, Refusal};
use crate::log::{Entry, Event};
use crate::words;
use std::collections::{BTreeMap, HashMap};

/// What is written of a seat whose family nobody could say.
pub const UNKNOWN: &str = "unknown";

pub fn is_unknown(family: &str) -> bool {
    family.trim().is_empty() || family.trim().eq_ignore_ascii_case(UNKNOWN)
}

/// Stands for the family where a person said yes to one exact commit ([crate::desk::Desk::yes]): that is enough by itself,
/// whoever wrote it. No seat's record can say it.
pub const PERSON: &str = "a person";

/// Whether these are the names of two families. Beside an unknown one nobody is another: it can be the reader's own.
pub(crate) fn is_other(family: &str, than: &str) -> bool {
    !is_unknown(family) && !is_unknown(than) && !fleetd_infra::seatfamily::same_eyes(family, than)
}

/// A seat, as the log names it, and its family.
pub type Reader = (String, String);

pub(crate) type ReadSeat = (String, String, bool);

fn is_same(seat: &str, as_: &str) -> bool {
    seat_of(seat).eq_ignore_ascii_case(seat_of(as_))
}

/// Whether the word of this seat counts for or against a change of this author: his own does not, nor one of his family, nor
/// one whose own family nobody knows.
pub fn counts(by: &str, family: &str, author: &str, of: &str) -> bool {
    family == PERSON || !is_unknown(family) && (is_unknown(of) || is_other(family, of)) && !is_same(by, author)
}

/// Whether the word of this seat is the answer a change waits for ([crate::kinds::Project::reader_wait_ms]): one that counts, and no
/// person's yes to its commit.
pub fn answers(by: &str, family: &str, c: &Change) -> bool {
    family != PERSON && counts(by, family, &c.author, &c.author_family)
}

/// Whether these have read enough for a change of this author.
pub(crate) fn enough(author: &str, of: &str, readers: &[Reader]) -> bool {
    let all: Vec<&Reader> = readers.iter().filter(|(by, family)| counts(by, family, author, of)).collect();
    match is_unknown(of) && !all.iter().any(|(_, family)| family == PERSON) {
        true => all.iter().any(|(a, f)| all.iter().any(|(b, g)| is_other(f, g) && !is_same(a, b))),
        false => !all.is_empty(),
    }
}

/// Whether later readers take this no back: enough of them with words of their own, or the very seat that said it.
pub(crate) fn takes_back(no: &words::No, author: &str, of: &str, later: &[ReadSeat]) -> bool {
    later.iter().any(|(by, family, _words)| is_same(by, &no.by) && counts(by, family, author, of))
        || enough(author, of, &later.iter().filter(|(_, _, words)| *words).map(|(by, family, _)| (by.clone(), family.clone())).collect::<Vec<Reader>>())
}

/// The changes that were refused only because too few had read them, and since when enough have. Read from the log, row by row.
#[derive(Debug, Default)]
pub(crate) struct ReadSince {
    /// The change, whether it stands refused for that, and when enough had read it.
    changes: BTreeMap<ChangeId, (Change, bool, Option<u64>)>,
    reads: HashMap<Oid, Vec<Reader>>,
    /// Each refusal only sees readings after it, as in the entry check.
    nos: HashMap<Oid, Refusals>,
}

#[derive(Debug, Default)]
struct Refusals {
    since: Vec<(words::No, usize)>,
    later: Vec<ReadSeat>,
}

impl Refusals {
    fn standing<'a>(&'a self, c: &'a Change) -> impl Iterator<Item = &'a words::No> {
        self.since.iter().rev().filter(|(no, start)| {
            counts(&no.by, &no.family, &c.author, &c.author_family)
                && !takes_back(no, &c.author, &c.author_family, &self.later[*start..])
        }).map(|(no, _)| no)
    }
    fn stands(&self, c: &Change) -> bool {
        self.standing(c).next().is_some()
    }
}

/// From the noes and reads of the waiting tips in log order, which still have a no to answer.
/// This decides whether to ask another reader, never whether to admit a change.
pub fn standing_no(rows: Vec<Entry>) -> impl Fn(&Change) -> bool {
    let mut since = ReadSince::default();
    for row in &rows { since.take(row); }
    move |c| since.nos.get(&c.tip).is_some_and(|held| held.stands(c))
}

impl ReadSince {
    pub(crate) fn take(&mut self, e: &Entry) {
        match &e.event {
            Event::Asked(c) if c.through.is_some() => drop(self.changes.remove(&c.id)),
            Event::Asked(c) => drop(self.changes.insert(c.id.clone(), (c.clone(), false, None))),
            Event::Refused { change, why, .. } if words::is_no(why) || matches!(why, Refusal::ReadFirst(_)) => {
                if let Some(r) = self.changes.get_mut(change) {
                    r.1 = true;
                    // A yes from before a no did not take it back.
                    r.2 = r.2.filter(|_| !words::is_no(why));
                }
            }
            Event::Refused { change, .. } => drop(self.changes.remove(change)),
            Event::Landed(l) => drop(self.changes.remove(&l.change)),
            Event::Beat { did, .. } => {
                if let Some(no) = words::no(did) {
                    let held = self.nos.entry(no.tip.clone()).or_default();
                    held.since.push((no, held.later.len()));
                }
            }
            Event::Read { tip, by, family, why, .. } => {
                let all = self.reads.entry(tip.clone()).or_default();
                all.push((by.clone(), family.clone()));
                let mut held = self.nos.get_mut(tip);
                if let Some(h) = held.as_mut() {
                    if family != PERSON {
                        h.later.push((by.clone(), family.clone(), why.is_some()));
                    }
                }
                for (c, _, at) in self.changes.values_mut().filter(|(c, _, at)| c.tip == *tip && at.is_none()) {
                    // The one that came now counts, and with the others it is enough.
                    let stands = held.as_ref().is_some_and(|h| h.stands(c));
                    *at = (!stands && counts(by, family, &c.author, &c.author_family) && enough(&c.author, &c.author_family, all)).then_some(e.at_ms);
                }
            }
            _ => {}
        }
    }

    /// Those that go in now: when enough had read them, and the change.
    pub(crate) fn all(&self) -> impl Iterator<Item = (u64, &Change)> {
        self.changes.values().filter(|(_, refused, _)| *refused).filter_map(|(c, _, at)| Some(((*at)?, c)))
    }

    /// The newest no of another seat than `by` that holds this change.
    pub(crate) fn no_of_another<'a>(&'a self, c: &'a Change, by: &str) -> Option<&'a words::No> {
        self.nos.get(&c.tip)?.standing(c).find(|no| !is_same(&no.by, by))
    }

    /// Everybody who has read this commit, in the log's order.
    pub(crate) fn of(&self, tip: &Oid) -> &[Reader] {
        self.reads.get(tip).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_names_of_one_family_are_not_another_familys_read() {
        for (one, two) in [("claude", "anthropic"), ("gemini", "gemini-agy"), ("codex", "openai-api-astra"), ("claude", "anthropic-api-opus"), ("deepseek", "demomb")] {
            for (family, of) in [(one, two), (two, one)] {
                assert!(!counts("reader", family, "author", of), "{family} read for {of}");
            }
            // Beside an author of unknown family, two names of one family are not two families.
            assert!(!enough("author", UNKNOWN, &[("a".into(), one.into()), ("b".into(), two.into())]));
        }
        assert!(counts("reader", "openai-api-astra", "author", "anthropic"));
    }
}
