//! Which parts of a project a change touches. The project says it, by its own command: one line a part, its folder or file and
//! then the parts it builds against.

use crate::kinds::Fault;
use std::collections::{BTreeMap, BTreeSet};

/// The files in no other part. Nothing is built from them, so they need no type check.
const REST: &str = ".";
/// All of a project that names no parts.
const WHOLE: &str = "*";

/// Whether anything is built from these parts.
pub fn built(parts: &BTreeSet<String>) -> bool {
    parts.iter().any(|p| p != REST)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts(BTreeMap<String, BTreeSet<String>>);

impl Parts {
    pub fn read(text: &str) -> Result<Self, Fault> {
        let mut all: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for line in text.lines() {
            let mut words = line.split_whitespace().map(String::from);
            if let Some(part) = words.next() {
                all.entry(part).or_default().extend(words);
            }
        }
        match all.values().flatten().find(|n| !all.contains_key(*n)) {
            _ if all.is_empty() => Err(Fault("the project's parts command names no part".into())),
            Some(n) => Err(Fault(format!("the project's parts command names {n:?} and does not say what it is"))),
            None => Ok(Self(all)),
        }
    }

    /// A project that names no parts is one part.
    pub fn whole() -> Self {
        Self([(WHOLE.to_string(), BTreeSet::new())].into())
    }

    /// Whether the project names a part so.
    pub fn has(&self, part: &str) -> bool {
        self.0.contains_key(part)
    }

    /// The parts with a changed file and all that build against them, however far. A file in no part is in all of them.
    pub fn touched(&self, paths: &BTreeSet<String>) -> BTreeSet<String> {
        let mut hit: BTreeSet<String> = BTreeSet::new();
        for path in paths {
            let all = |part: &str| part == REST || part == WHOLE;
            let above = |part: &&String| all(part) || path.strip_prefix(part.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            match self.0.keys().filter(above).max_by_key(|p| if all(p) { 0 } else { p.len() }) {
                Some(part) => hit.insert(part.clone()),
                None => return self.0.keys().cloned().collect(),
            };
        }
        loop {
            let more: Vec<String> = self.0.iter().filter(|(n, needs)| !hit.contains(*n) && !needs.is_disjoint(&hit)).map(|(n, _)| n.clone()).collect();
            if more.is_empty() {
                return hit;
            }
            hit.extend(more);
        }
    }
}
