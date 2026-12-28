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

/// Whether later readers take this no back: enough of them, or the very seat that said it.
pub(crate) fn takes_back(no: &words::No, author: &str, of: &str, later: &[Reader]) -> bool {
    enough(author, of, later) || later.iter().any(|(by, family)| is_same(by, &no.by) && counts(by, family, author, of))
}

/// The changes that were refused only because too few had read them, and since when enough have. Read from the log, row by row.
#[derive(Debug, Default)]
pub(crate) struct ReadSince {
    /// The change, whether it stands refused for that, and when enough had read it.
    changes: BTreeMap<ChangeId, (Change, bool, Option<u64>)>,
    reads: HashMap<Oid, Vec<Reader>>,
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
            Event::Read { tip, by, family } => {
                let all = self.reads.entry(tip.clone()).or_default();
                all.push((by.clone(), family.clone()));
                for (c, _, at) in self.changes.values_mut().filter(|(c, _, at)| c.tip == *tip && at.is_none()) {
                    // The one that came now counts, and with the others it is enough.
                    *at = (counts(by, family, &c.author, &c.author_family) && enough(&c.author, &c.author_family, all)).then_some(e.at_ms);
                }
            }
            _ => {}
        }
    }

    /// Those that go in now: when enough had read them, and the change.
    pub(crate) fn all(&self) -> impl Iterator<Item = (u64, &Change)> {
        self.changes.values().filter(|(_, refused, _)| *refused).filter_map(|(c, _, at)| Some(((*at)?, c)))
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
        for (one, two) in [("claude", "anthropic"), ("gemini", "gemini-agy"), ("codex", "openai-api-astra"), ("claude", "anthropic-api-opus"), ("deepseek", "demolb")] {
            for (family, of) in [(one, two), (two, one)] {
                assert!(!counts("reader", family, "author", of), "{family} read for {of}");
            }
            // Beside an author of unknown family, two names of one family are not two families.
            assert!(!enough("author", UNKNOWN, &[("a".into(), one.into()), ("b".into(), two.into())]));
        }
        assert!(counts("reader", "openai-api-astra", "author", "anthropic"));
    }
}
