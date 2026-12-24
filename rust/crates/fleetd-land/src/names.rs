//! How many of the changes that a red test took out were the right ones, by the word of named seats. It is a number to read, and
//! opens and closes nothing.

use crate::kinds::{Because, ChangeId, Fault, Landed, TestId};
use crate::log::{Entry, Event, Log};
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct Names {
    /// Found, by the commit it landed as, with the test that found it; and what was said of it.
    found: BTreeMap<String, (ChangeId, TestId, Option<bool>)>,
    landed: BTreeMap<ChangeId, String>,
}

impl Names {
    pub(crate) fn take(&mut self, e: &Entry) {
        match &e.event {
            Event::Landed(l) if l.undoes.is_none() => drop(self.landed.insert(l.change.clone(), l.place.commit.to_string())),
            Event::TakenOut { change, because: Because::Test(test), .. } => {
                if let Some(at) = self.landed.get(change) {
                    self.found.entry(at.clone()).or_insert_with(|| (change.clone(), test.clone(), None));
                }
            }
            // Engines before this one wrote it of those that they only named.
            Event::Found { change, landed, test } => drop(self.found.entry(landed.to_string()).or_insert_with(|| (change.clone(), test.clone(), None))),
            Event::Judged { landed, right, .. } => {
                // Once wrong, no later word makes it count.
                if let Some((_, _, said)) = self.found.get_mut(landed.as_str()).filter(|(_, _, said)| *said != Some(false)) {
                    *said = Some(*right);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (self.found.len() * std::mem::size_of::<(String, (ChangeId, TestId, Option<bool>))>()
            + self.landed.len() * std::mem::size_of::<(ChangeId, String)>()) as u64
    }

    pub fn read(rows: &[Entry]) -> Self {
        let mut names = Self::default();
        for e in rows {
            names.take(e);
        }
        names
    }

    pub fn say(&self) -> Vec<String> {
        let said = |right: bool| self.found.values().filter(|(_, _, said)| *said == Some(right)).count();
        let mut out = vec![format!("takes out: by itself, each with a proof of its own; {} judged right, {} wrong", said(true), said(false))];
        let open = self.found.values().filter(|(_, _, said)| said.is_none());
        out.extend(open.map(|(change, test, _)| format!("FOUND {} by {test}: nobody has said whether that is right", change.0)));
        out
    }
}

/// What a named seat says of a change that was found: by the name of the change, or the first letters of its commit.
pub fn judge(log: &dyn Log, name: &str, by: &str, right: bool, why: &str, now_ms: u64) -> Result<String, Fault> {
    if why.trim().is_empty() || by.trim().is_empty() {
        return Err(Fault("needs who says it and why".into()));
    }
    let rows = log.after(0, usize::MAX)?;
    let names = Names::read(&rows);
    let is = |l: &Landed| (l.change.0 == name || name.len() >= 7 && l.place.commit.as_str().starts_with(name)) && names.found.contains_key(l.place.commit.as_str());
    let Some(Landed { change, place, .. }) = last(&rows, is).cloned() else { return Err(Fault(format!("no test has found {name}, so there is nothing to judge"))) };
    if last(&rows, |l| l.place.commit == place.commit).is_some_and(|l| seat(&l.author) == seat(by)) {
        return Err(Fault(format!("{by} wrote {}: somebody else judges it", change.0)));
    }
    let line = format!("{by} says {} was {}: {why}", change.0, if right { "the right name" } else { "a wrong name" });
    log.append(now_ms, Event::Judged { change, landed: place.commit, by: by.into(), right, why: why.into() })?;
    Ok(line)
}

/// The name alone, without what stands behind it of how it came.
fn seat(by: &str) -> &str {
    by.split(" (").next().unwrap_or_default()
}

fn last(rows: &[Entry], is: impl Fn(&Landed) -> bool) -> Option<&Landed> {
    rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { is(l).then_some(l) } else { None })
}
