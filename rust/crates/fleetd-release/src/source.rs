//! Which commit may go out: the daily release and the export follower both ask [`newest`], and neither decides it again.
//!
//! It is the newest release that ran live and stood (its post-flip watch passed, or its successor replaced it unharmed), that
//! HARM-1 found no wrong allow in, and on which every test of the project has an answer and none is red. One of which any of
//! this is not known is passed over, and said. None is taken for want of a better one, and no setting takes a part of it away.

use crate::export::follow::{expand_path, flips, harm1_gate, harm1_receipt, harm1_store, sha_matches};
use fleetd_infra::routeread::project_identity;
use fleetd_land::answered::{self, RequiredChecks, Stand};
use fleetd_land::{lands, project::Kept};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) struct Ask<'a> {
    pub(crate) global: &'a Path,
    pub(crate) cfg: &'a BTreeMap<String, Value>,
    /// Where the release follower keeps its records.
    pub(crate) follower_estate: &'a Path,
    pub(crate) repo: &'a Path,
    pub(crate) now_secs: u64,
    /// A commit somebody pinned: it or none.
    pub(crate) only: Option<&'a str>,
    /// What has gone out already: nothing older is asked for.
    pub(crate) have: Option<&'a str>,
}

pub(crate) struct Source {
    pub(crate) found: Option<String>,
    /// Those newer than it, or all when there is none, newest first, each with what it lacks.
    pub(crate) passed_over: Vec<(String, String)>,
    /// The newest that lacks nothing but its HARM-1 run.
    pub(crate) lacks_run: Option<String>,
    /// Which of those passed over that stood lacks least.
    near: Option<usize>,
    /// The flip or watch that is open now.
    open: Option<String>,
}

impl Source {
    pub(crate) fn nearest(&self) -> Option<&str> {
        self.near.map(|n| self.passed_over[n].0.as_str())
    }

    /// What was passed over, and what the nearest of them lacks.
    pub(crate) fn why(&self) -> String {
        let Some((sha, lacks)) = self.near.map(|n| &self.passed_over[n]) else {
            let fell = self.passed_over.iter().take(3).map(|(sha, why)| format!("{}: {why}", &sha[..12]));
            return ["no release that ran live stood".to_owned()].into_iter().chain(fell).chain(self.open.clone()).collect::<Vec<_>>().join("; ");
        };
        let than = if self.found.is_some() { "newer " } else { "" };
        format!("{} {than}passed over, none may go out; nearest is {}: {lacks}", self.passed_over.len(), &sha[..12])
    }
}

pub(crate) fn newest(ask: &Ask) -> Result<Source, String> {
    let flips = flips(ask.follower_estate, ask.cfg, ask.now_secs)?;
    let (mut found, mut seen, mut ran) = (None, BTreeSet::new(), Vec::new());
    for end in flips.ends.iter().rev().filter(|e| ask.only.is_none_or(|only| only == e.sha)) {
        if ask.have.is_some_and(|have| sha_matches(have, &end.sha)) {
            found = Some(end.sha.clone());
            break;
        }
        if seen.insert(end.sha.as_str()) {
            ran.push((end.sha.clone(), flips.stood(&end.sha)));
        }
    }
    let stood: Vec<String> = ran.iter().filter(|(_, stood)| stood.is_ok()).map(|(sha, _)| sha.clone()).collect();
    let answers = if stood.is_empty() {
        BTreeMap::new()
    } else {
        let kept = landing_kept(ask)?;
        answered::on_with_checks(&kept.log, &stood, ask.now_secs.saturating_mul(1000), RequiredChecks::from_project(&kept.project)).map_err(|e| e.0)?
    };
    let store = harm1_store(ask.cfg, ask.global);
    let mut said = Source { found: None, passed_over: Vec::new(), lacks_run: None, near: None, open: flips.open };
    let mut least = None;
    for (sha, stood) in ran {
        let (left, lacks) = match stood {
            Err(why) => (None, why),
            Ok(()) => match (unanswered(answers.get(&sha)), harm1_gate(ask.cfg, ask.global, ask.repo, &sha)) {
                (None, Ok(_)) => {
                    found = Some(sha);
                    break;
                }
                (None, Err(why)) => {
                    if said.lacks_run.is_none() && std::fs::symlink_metadata(harm1_receipt(&store, &sha)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                        said.lacks_run = Some(sha.clone());
                    }
                    (Some((0, true)), why)
                }
                (Some((n, why)), Ok(_)) => (Some((n, false)), why),
                (Some((n, why)), Err(_)) => (Some((n, true)), format!("{why}; and HARM-1 has not passed it")),
            },
        };
        if left.is_some() && (least.is_none() || left < least) {
            (least, said.near) = (left, Some(said.passed_over.len()));
        }
        said.passed_over.push((sha, lacks));
    }
    said.found = found;
    Ok(said)
}

/// How many answers this commit lacks, or has the wrong way, and which.
fn unanswered(stand: Option<&Stand>) -> Option<(usize, String)> {
    let Some(s) = stand else {
        return Some((usize::MAX, "its tests were never all asked on it, or so long ago that the landing log does not hold them all".to_owned()));
    };
    let some = |names: &[String]| names.iter().take(3).cloned().collect::<Vec<_>>().join(", ") + if names.len() > 3 { ", ..." } else { "" };
    let n = s.red.len() + s.open.len();
    let red = (!s.red.is_empty()).then(|| format!("{} failed", some(&s.red)));
    let open = (!s.open.is_empty()).then(|| format!("{} of its {} tests has no answer: {}", s.open.len(), s.tests, some(&s.open)));
    (n > 0).then(|| (n, red.into_iter().chain(open).collect::<Vec<_>>().join("; ")))
}

/// The landing engine settings of this repository, found as the release follower finds them.
fn landing_kept(ask: &Ask) -> Result<Kept, String> {
    let settings = match ask.cfg.get("release.follow.land_settings").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(named) => PathBuf::from(expand_path(named, ask.global)),
        None => {
            let folder = ask.global.join(lands::FOLDER);
            lands::settings_of(&folder, &project_identity(ask.repo))
                .ok_or_else(|| format!("no landing log in {} is of {}, so no test is known to have passed", folder.display(), ask.repo.display()))?
        }
    };
    Kept::read(&settings).map_err(|e| e.0)
}
