//! Which commit may go out: the daily release and the pass for a release's proofs both ask [`newest`], and neither decides it again.
//!
//! It is the newest release that ran live and stood (its post-flip watch passed, or its successor replaced it unharmed), that
//! HARM-1 found no wrong allow in, and on which every test of the project has an answer and none is red. One of which any of
//! this is not known is passed over, and said. So is one that a row keeps from going live (`fab release follow not-without`). None is taken for want of a better one, and no setting takes a part of it away.

use crate::answers;
use crate::proofs::{flips, harm1_gate, harm1_receipt, harm1_store, STATE_DIR};
use crate::release_follow_rows;
use crate::release_follow_watch::WATCH_ENDS_KEPT;
use crate::release_follower::RealHost;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::routeread::project_identity;
use fleetd_land::answered::{self, OwnRun, RequiredChecks, Stand};
use fleetd_land::kinds::{Answer, Check};
use fleetd_land::{lands, project::Kept};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// So long after it stood a release that may go out is new enough for the day's.
const FRESH_S: u64 = 6 * 3600;
/// The most one git question of a row may take.
const ROW_GIT_S: u64 = 60;

pub(crate) struct Ask<'a> {
    pub(crate) global: &'a Path,
    pub(crate) cfg: &'a BTreeMap<String, Value>,
    /// Where the release follower keeps its records.
    pub(crate) follower_estate: &'a Path,
    pub(crate) repo: &'a Path,
    pub(crate) now_secs: u64,
}

pub(crate) struct Source {
    pub(crate) found: Option<String>,
    /// Those newer than it, or all when there is none, newest first, each with what it lacks.
    pub(crate) passed_over: Vec<(String, String)>,
    /// The newest that lacks nothing but its HARM-1 run.
    pub(crate) lacks_run: Option<String>,
    /// The newest that stood, when no HARM-1 run of it has ended, whatever else it lacks: a wrong allow is found while it is young.
    pub(crate) newest_not_run: Option<String>,
    /// What the HARM-1 run of the newest that has one found, in words. None if a newer one was clean: that fault is cured,
    /// whichever it was.
    pub(crate) harm1_red: Option<String>,
    /// The newest that lacks only what a run may ask once more ([`few`]) and was not asked yet.
    pub(crate) asks: Option<String>,
    /// One of main that no round listed, to be asked its own whole list. None while one that may go out is [`FRESH_S`] young: it costs
    /// as much as a round of main.
    pub(crate) asks_all: Option<String>,
    /// Those that lack no answer by the landing log as it is now, for the pass to keep ([`Whole`]).
    pub(crate) whole: Vec<String>,
    /// Which of those passed over that stood lacks least.
    near: Option<usize>,
    /// The newest of those passed over that a row keeps back, and that row in its words, or why the rows do not read.
    held: Option<(String, String)>,
    /// The flip or watch that is open now.
    open: Option<String>,
}

impl Source {
    /// What a row keeps back, in one line.
    pub(crate) fn held(&self) -> Option<String> {
        self.held.as_ref().map(|(sha, row)| format!("{} is kept back by {row}", &sha[..12]))
    }

    /// What was passed over, and what the nearest of them lacks.
    pub(crate) fn why(&self) -> String {
        let Some((sha, lacks)) = self.near.map(|n| &self.passed_over[n]) else {
            let none = if self.held.is_some() { "no release that ran live may go out" } else { "no release that ran live stood" };
            let fell = self.passed_over.iter().filter(|(sha, _)| self.held.as_ref().is_none_or(|(h, _)| h != sha)).take(3).map(|(sha, why)| format!("{}: {why}", &sha[..12]));
            return [none.to_owned()].into_iter().chain(self.held()).chain(fell).chain(self.open.clone()).collect::<Vec<_>>().join("; ");
        };
        let than = if self.found.is_some() { "newer " } else { "" };
        let held = self.held().map(|h| format!("; {h}")).unwrap_or_default();
        format!("{} {than}passed over, none may go out; nearest is {}: {lacks}{held}", self.passed_over.len(), &sha[..12])
    }
}

pub(crate) fn newest(ask: &Ask) -> Result<Source, String> {
    let flips = flips(ask.follower_estate, ask.cfg, ask.now_secs)?;
    let (mut found, mut seen, mut ran) = (None, BTreeSet::new(), Vec::new());
    // What a row keeps from going live does not go out either, and a row that does not read may be about any commit.
    let rows = release_follow_rows::standing_in(ask.follower_estate);
    let mut git = RealHost { timeout_s: ROW_GIT_S, lag_page: &|_, _, _| Err("this pass pages nobody".to_owned()) };
    let mut held = None;
    for end in flips.ends.iter().rev() {
        if seen.insert(end.sha.as_str()) {
            let stood = flips.stood(&end.sha).and_then(|()| match release_follow_rows::refuses(&rows, &mut git, ask.repo, &end.sha) {
                None => Ok(()),
                Some(row) => {
                    held.get_or_insert_with(|| (end.sha.clone(), row.clone()));
                    Err(row)
                }
            });
            ran.push((end.sha.clone(), stood));
        }
    }
    let stood: Vec<String> = ran.iter().filter(|(_, stood)| stood.is_ok()).map(|(sha, _)| sha.clone()).collect();
    // Of main, and no round stopped at them or it left [`much`] open; a project that names no parts has nothing to list them by.
    let mut unlisted = BTreeSet::new();
    let mut stands = if stood.is_empty() {
        BTreeMap::new()
    } else {
        let kept = landing_kept(ask)?;
        let own: Vec<OwnRun> = stood.iter().filter_map(|sha| answers::own_run(ask.global, sha)).collect();
        let said = answered::on_with_checks(&kept.log, &stood, ask.now_secs.saturating_mul(1000), RequiredChecks::from_project(&kept.project), &own).map_err(|e| e.0)?;
        if !kept.project.tests_parts.is_empty() {
            unlisted = said.landed.iter().filter(|sha| said.stands.get(*sha).is_none_or(much)).cloned().collect();
        }
        said.stands
    };
    let store = harm1_store(ask.cfg, ask.global);
    let mut said = Source { found: None, passed_over: Vec::new(), lacks_run: None, newest_not_run: None, harm1_red: None, asks: None, asks_all: None, whole: Vec::new(), near: None, held, open: flips.open };
    let no_receipt = |sha: &str| std::fs::symlink_metadata(harm1_receipt(&store, sha)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    said.newest_not_run = stood.first().filter(|sha| no_receipt(sha)).cloned();
    let kept_whole = Whole::read(ask.global);
    let (mut least, mut clean) = (None, false);
    // The newest unlisted one that HARM-1 passed, and the newest that it was not run on: what it refused is not worth its tests.
    let (mut all_of, mut all_of_next) = (None, None);
    for (sha, stood) in ran {
        let few = stands.get(&sha).is_some_and(|s| few(s).is_some());
        match (answers::asked(ask.global, &sha), stands.get_mut(&sha)) {
            (Some(asked), Some(stand)) => told(stand, &asked),
            (None, _) if few && stood.is_ok() && said.asks.is_none() => said.asks = Some(sha.clone()),
            _ => {}
        }
        let unanswered = match stands.get(&sha) {
            None if kept_whole.0.contains_key(&sha) => None,
            stand => unanswered(stand),
        };
        if unanswered.is_none() {
            said.whole.push(sha.clone());
        }
        let lists = unanswered.is_some() && unlisted.contains(&sha);
        let (left, lacks) = match stood {
            Err(why) => (None, why),
            Ok(()) => match (unanswered, harm1_gate(ask.cfg, ask.global, ask.repo, &sha)) {
                (None, Ok(_)) => {
                    found = Some(sha);
                    break;
                }
                (None, Err(why)) => {
                    let no_receipt = no_receipt(&sha);
                    if no_receipt && said.lacks_run.is_none() {
                        said.lacks_run = Some(sha.clone());
                    } else if !no_receipt && !clean && said.harm1_red.is_none() {
                        said.harm1_red = Some(why.clone());
                    }
                    (Some((0, true)), why)
                }
                (Some((n, why)), Ok(_)) => {
                    if lists && all_of.is_none() {
                        all_of = Some(sha.clone());
                    }
                    clean = true;
                    (Some((n, false)), why)
                }
                (Some((n, why)), Err(red)) => {
                    if !no_receipt(&sha) {
                        if !clean && said.harm1_red.is_none() {
                            said.harm1_red = Some(red);
                        }
                    } else if lists && all_of_next.is_none() {
                        all_of_next = Some(sha.clone());
                    }
                    (Some((n, true)), format!("{why}; and HARM-1 has not passed it"))
                }
            },
        };
        if left.is_some() && (least.is_none() || left < least) {
            (least, said.near) = (left, Some(said.passed_over.len()));
        }
        said.passed_over.push((sha, lacks));
    }
    let fresh = |sha: &String| flips.ends.iter().any(|e| e.sha == *sha && e.ended_at.saturating_add(FRESH_S) > ask.now_secs);
    if !found.as_ref().is_some_and(fresh) {
        said.asks_all = all_of.or(all_of_next);
    }
    said.found = found;
    Ok(said)
}

/// The releases of which the pass found that they lack no answer, each with the second it did. The landing log
/// leaves out old rows from time to time, and a release that was proven at night was "never all asked" by morning.
/// What the log still holds of a release always comes first, so a red told since counts.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Whole(BTreeMap<String, u64>);

impl Whole {
    fn path(global: &Path) -> PathBuf {
        global.join(STATE_DIR).join("whole.json")
    }

    /// One that does not read names no release.
    fn read(global: &Path) -> Self {
        read_regular(&Self::path(global)).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
    }

    /// The pass adds what it found; the newest [`WATCH_ENDS_KEPT`] stay, as no older release is asked for.
    pub(crate) fn keep(global: &Path, found: &[String], now_secs: u64) -> Result<(), String> {
        let mut kept = Self::read(global);
        let had = kept.0.len();
        for sha in found {
            kept.0.entry(sha.clone()).or_insert(now_secs);
        }
        if kept.0.len() == had {
            return Ok(());
        }
        while kept.0.len() > WATCH_ENDS_KEPT {
            let Some(oldest) = kept.0.iter().min_by_key(|(_, at)| **at).map(|(sha, _)| sha.clone()) else { break };
            kept.0.remove(&oldest);
        }
        let (to, raw) = (Self::path(global), serde_json::to_vec(&kept).map_err(|e| e.to_string())?);
        replace_atomic(&to, &raw, ReplaceOptions { mode: 0o600 }).map(drop).map_err(|e| format!("{}: {e}", to.display()))
    }
}

/// What the run said that asked them once more ([`answers`]). A red one it cleared stays cleared until it fails again.
fn told(stand: &mut Stand, asked: &answers::Asked) {
    if stand.red_at_ms < asked.at.saturating_mul(1000) {
        stand.red.retain(|name| !(asked.were_red.contains(name) && asked.answers.get(name) == Some(&Answer::Passed)));
    }
    for name in std::mem::take(&mut stand.open) {
        match asked.answers.get(&name) {
            Some(Answer::Passed) => {}
            Some(Answer::Failed) => stand.red.push(name),
            _ => stand.open.push(name),
        }
    }
}

/// What a run asks of a commit that lacks no more than a few answers: each that is missing, and each test that is red. None when
/// it lacks more or nothing, when a type check is missing, which only the landing asks, or when a check is red: no load does that.
pub(crate) fn few(stand: &Stand) -> Option<Vec<answers::Owed>> {
    let owed = |name: &String, was_red: bool| {
        let check = answered::check_named(name).filter(|c| !was_red || matches!(c, Check::Test(_)))?;
        Some(answers::Owed { name: name.clone(), check, was_red })
    };
    (1..=answers::MOST).contains(&(stand.open.len() + stand.red.len())).then_some(())?;
    stand.open.iter().map(|n| owed(n, false)).chain(stand.red.iter().map(|n| owed(n, true))).collect()
}

/// A round of main listed it and left more open than is asked one by one, and none of its tests is red: it is asked
/// its whole list as one that no round listed.
pub(crate) fn much(stand: &Stand) -> bool {
    stand.red.is_empty() && stand.open.len() > answers::MOST
}

/// What the landing log holds of a commit.
pub(crate) enum Standing {
    /// It did not land on main, or so long ago that the log left it out.
    Off,
    /// It is of main, and its tests were never all asked.
    Unlisted,
    Listed(Stand),
}

/// What the landing log says of this commit, and the project's settings to ask by.
pub(crate) fn stand(ask: &Ask, sha: &str) -> Result<(Kept, Standing), String> {
    let kept = landing_kept(ask)?;
    let own: Vec<OwnRun> = answers::own_run(ask.global, sha).into_iter().collect();
    let mut said = answered::on_with_checks(&kept.log, &[sha.to_owned()], ask.now_secs.saturating_mul(1000), RequiredChecks::from_project(&kept.project), &own).map_err(|e| e.0)?;
    let of = match said.stands.remove(sha) {
        Some(stand) => Standing::Listed(stand),
        None if said.landed.contains(sha) => Standing::Unlisted,
        None => Standing::Off,
    };
    Ok((kept, of))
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
    let folder = ask.global.join(lands::FOLDER);
    let settings = lands::settings_of(&folder, &project_identity(ask.repo))
        .ok_or_else(|| format!("no landing log in {} is of {}, so no test is known to have passed", folder.display(), ask.repo.display()))?;
    Kept::read(&settings).map_err(|e| e.0)
}
