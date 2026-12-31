//! The commits of each move of main, and the release flips, folded into the one `Land` that the readers of main's moves share
//! (a conflict's arrival, the rollout count, the flip an incident waits for).

use super::Held;
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_apply, LandEvent};
use fleetd_bones::Bones;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const FLIPS: &str = "timer:kernel:source:release-flips";

/// The commits a move of main brought, newest first, each with its parents.
fn brought(repo: &Path, old: &str, new: &str, timeout_s: u64) -> Vec<(String, Vec<String>)> {
    let bound = Duration::from_secs(timeout_s.clamp(1, 300));
    let got = crate::land::git::run(repo, &["log", "--topo-order", "--format=%H %P", new, &format!("^{old}")], bound, &[]);
    let commit = |line: &str| {
        let mut words = line.split_whitespace().map(str::to_owned);
        Some((words.next()?, words.collect()))
    };
    if got.ok() { got.out.lines().filter_map(commit).collect() } else { Vec::new() }
}

/// Each commit to the first move of a chain that reaches it. None: one of the moves went back, which only a call of its own
/// can read.
fn by_move(repo: &Path, chain: &[(String, String)], timeout_s: u64) -> Option<Vec<Vec<String>>> {
    let commits = brought(repo, &chain.first()?.0, &chain.last()?.1, timeout_s);
    let mut first: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, (_, new)) in chain.iter().enumerate() {
        first.entry(new).or_insert(i);
    }
    let (mut got, mut from) = (vec![Vec::new(); chain.len()], vec![BTreeSet::new(); chain.len()]);
    // A child comes before its parents.
    for (sha, parents) in &commits {
        let Some(at) = first.get(sha.as_str()).copied() else { continue };
        for parent in parents {
            first.entry(parent).and_modify(|i| *i = at.min(*i)).or_insert(at);
            from[at].insert(parent.as_str());
        }
        got[at].push(sha.clone());
    }
    let forward = chain.iter().enumerate().all(|(i, (old, new))| got[i].contains(new) && from[i].contains(old.as_str()));
    forward.then_some(got)
}

/// What the moves of a chain brought.
fn by_halves(repo: &Path, chain: &[(String, String)], timeout_s: u64) -> Vec<Vec<String>> {
    if let [(old, new)] = chain {
        return vec![brought(repo, old, new, timeout_s).into_iter().map(|c| c.0).collect()];
    }
    by_move(repo, chain, timeout_s).unwrap_or_else(|| {
        let (left, right) = chain.split_at(chain.len() / 2);
        [by_halves(repo, left, timeout_s), by_halves(repo, right, timeout_s)].concat()
    })
}

/// What each move brought, by one git call for a run of moves that follow one another.
pub fn moves_commits(repo: &Path, moves: &[(String, String)], timeout_s: u64) -> Vec<Vec<String>> {
    let (mut out, mut rest) = (Vec::with_capacity(moves.len()), moves);
    while !rest.is_empty() {
        let (chain, after) = rest.split_at(1 + rest.windows(2).take_while(|w| w[0].1 == w[1].0).count());
        out.extend(by_halves(repo, chain, timeout_s));
        rest = after;
    }
    out
}

/// Folds each release flip into the lands.
struct Flips(Held);

impl Body for Flips {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut l = hold(&self.0);
        let mut changed = false;
        for e in ctx.events().iter().filter(|e| e.etype == "release.flipped") {
            let commit = e.data.get("commit").and_then(Value::as_str).unwrap_or("");
            if commit.is_empty() {
                continue;
            }
            lands_apply(&mut l.lands, LandEvent::ReleaseFlipped {
                commit: commit.into(),
                at: secs(e.at),
                action: e.data.get("action").and_then(Value::as_str).map(str::to_owned),
            });
            changed = true;
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

pub(super) fn mount(bones: &Bones, land: &Held) -> Result<(), String> {
    let inputs = vec![Input::Event("release.flipped".into())];
    bones.mount(FLIPS, Mount { inputs, due_in: None, at_start: false, doc: "the release flips, for whoever waits for one".into(), body: Box::new(Flips(Arc::clone(land))) })
}
