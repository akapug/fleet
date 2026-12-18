//! The by-word merge of a keyed words setting (`<word>=<value>` rows), shared by every reader of the settings file: the
//! store's resolver and duty 2's own read answer one override alike.

use std::collections::{BTreeMap, BTreeSet};

pub fn merge_words(base: &[String], over: &[String]) -> Vec<String> {
    let name_of = |w: &str| w.split_once('=').map(|(n, _)| n.trim().to_string());
    let mut named: BTreeMap<String, &String> = BTreeMap::new();
    for w in over {
        if let Some(n) = name_of(w) { named.insert(n, w); }
    }
    let (mut out, mut done) = (Vec::new(), BTreeSet::new());
    let place = |n: String, out: &mut Vec<String>, done: &mut BTreeSet<String>| {
        if named.get(&n).is_some_and(|r| r.split_once('=').is_some_and(|(_, v)| !v.trim().is_empty())) {
            out.push(named[&n].clone());
        }
        done.insert(n);
    };
    for w in base {
        match name_of(w) {
            Some(n) if named.contains_key(&n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
            _ => out.push(w.clone()),
        }
    }
    for w in over {
        match name_of(w) {
            None => if !out.contains(w) { out.push(w.clone()); },
            Some(n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
        }
    }
    out
}
