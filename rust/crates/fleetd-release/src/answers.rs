//! What a release has no answer from, or a red one from a test, is asked once more, on its own commit, and `source`
//! reads what was said beside the landing log. The landing asks on the newest head and then goes on: what is lost
//! or fails there under load is never asked again of that commit, and one lost answer of 18,451 kept a release from
//! the public, as did one red of a test that passes alone on most heads of that day. Asked once, then judged: a
//! test that says nothing here either has no answer, and one that fails is red. One that was red has to pass twice,
//! the landing log's own rule after a red. A release that no round of main stopped at has no list to lack anything
//! from: its own whole list is asked first, once ([`OwnRun`]), and then it is judged like any other. So no release
//! waits for main to stand still.

use crate::proofs::{self, Launch};
use crate::{source, ReleaseSettings};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_land::answered::OwnRun;
use fleetd_land::kinds::{Answer, Check, Place};
use fleetd_land::project::{self, Kept, Row};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A release that lacks more than this was never tested as a whole, or is broken, and the next one will be sooner.
pub(crate) const MOST: usize = 40;
const LINE: &str = "release-answer";
const PRINTED: &str = "| ";

/// What one run was told, by the words the stand has for each.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Asked {
    pub(crate) at: u64,
    pub(crate) job: String,
    pub(crate) answers: BTreeMap<String, Answer>,
    /// Those that were red when they were asked: each ran twice, and its answer is the worse of the two.
    #[serde(default)]
    pub(crate) were_red: BTreeSet<String>,
}

/// One thing a run may ask of a release.
pub(crate) struct Owed {
    pub(crate) name: String,
    pub(crate) check: Check,
    pub(crate) was_red: bool,
}

pub(crate) fn receipt(global: &Path, sha: &str) -> PathBuf {
    global.join(proofs::STATE_DIR).join("answers").join(format!("{sha}.json"))
}

/// None: this commit was not asked. A record that does not read was, and says nothing.
pub(crate) fn asked(global: &Path, sha: &str) -> Option<Asked> {
    match read_regular(&receipt(global, sha)) {
        Ok(raw) => Some(serde_json::from_slice(&raw).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(Asked::default()),
    }
}

pub(crate) fn own_receipt(global: &Path, sha: &str) -> PathBuf {
    global.join(proofs::STATE_DIR).join("own").join(format!("{sha}.json"))
}

/// One that does not read is none, and is asked again.
pub(crate) fn own_run(global: &Path, sha: &str) -> Option<OwnRun> {
    read_regular(&own_receipt(global, sha)).ok().and_then(|raw| serde_json::from_slice(&raw).ok())
}

/// `fab release proofs --ask SHA`, in the unit the pass starts.
pub(crate) fn serve(settings: &ReleaseSettings, launch: &Launch, sha: &str, now_secs: u64) -> CliAnswer {
    match ask(settings, launch, sha, now_secs) {
        Ok(lines) => CliAnswer::out(0, lines),
        Err(why) => CliAnswer::refuse(1, format!("fab release proofs --ask: {why}")),
    }
}

fn ask(settings: &ReleaseSettings, launch: &Launch, sha: &str, now_secs: u64) -> Result<Vec<String>, String> {
    let global = settings.global_root.as_deref().unwrap_or(&settings.estate_root);
    let cfg = proofs::load_fleet_settings(global, now_secs)?;
    let estate = proofs::resolve_follower_estate(&cfg, global, &settings.estate_root, &settings.door).ok_or("no release has run live here")?;
    let repo = proofs::resolve_home_repo(&estate.join(crate::release_follower::LIVE_LINK))?;
    let from = source::Ask { global, cfg: &cfg, follower_estate: &estate, repo: &repo, now_secs };
    let (kept, stand) = source::stand(&from, sha)?;
    let write = |to: PathBuf, raw: Result<Vec<u8>, serde_json::Error>| {
        fs::create_dir_all(to.parent().unwrap_or(global)).map_err(|e| format!("{}: {e}", to.display()))?;
        replace_atomic(&to, &raw.map_err(|e| e.to_string())?, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", to.display()))
    };
    let stand = match stand {
        source::Standing::Off => return Err(format!("{sha} is no commit of main that the landing log holds")),
        source::Standing::Unlisted => {
            let whole = ask_whole(launch, &kept, &repo, place(&repo, sha)?, now_secs)?;
            let count = |said: Option<bool>| whole.tests.iter().filter(|(_, _, passed)| *passed == said).count();
            let line = format!("{sha}: {} tests, {} passed, {} failed, {} said nothing", whole.tests.len(), count(Some(true)), count(Some(false)), count(None));
            write(own_receipt(global, sha), serde_json::to_vec(&whole))?;
            return Ok(vec![line]);
        }
        source::Standing::Listed(stand) => stand,
    };
    let owed = source::few(&stand).ok_or_else(|| format!("{sha} does not lack from 1 to {MOST} answers that a run may ask"))?;
    let place = place(&repo, sha)?;
    let mut asked = run(launch, &kept, &repo, &place, &owed)?;
    asked.at = now_secs;
    write(receipt(global, sha), serde_json::to_vec(&asked))?;
    Ok(asked.answers.iter().map(|(test, said)| format!("{test}: {said:?}")).collect())
}

/// Every test of this commit, by the project's own commands that list and run a whole part (`tests_parts`), one job after the
/// other. A part that did not list all it has is no list, and one cut half way was not asked: then nothing is filed, and it is
/// asked again later. A test that said nothing has no answer.
fn ask_whole(launch: &Launch, kept: &Kept, repo: &Path, place: Place, now_secs: u64) -> Result<OwnRun, String> {
    let parts = &kept.project.tests_parts;
    if parts.is_empty() {
        return Err(format!("the row of {} names no tests_parts, so nothing lists a whole commit", kept.project.name));
    }
    project::check_tests_parts(parts).map_err(|e| e.0)?;
    // As a test asked alone is sent.
    let words = kept.project.jobs.test.as_ref().unwrap_or(&kept.project.job);
    let mut tests: BTreeMap<_, (Option<String>, Option<bool>)> = BTreeMap::new();
    for part in parts {
        let mut cmd = job(launch, repo, &place, words);
        let out = cmd.arg("--").args(project::splice_lister(part.clone())).output().map_err(|e| format!("{}: {e}", launch.fab[0]))?;
        if job_named(&out).is_none() {
            return Err(format!("no job began: {}", last_words(&out)));
        }
        let (said, by) = (String::from_utf8_lossy(&out.stdout), format!("the job of {}", part.last().map_or("a part", String::as_str)));
        for row in project::listed_rows(&by, &said).map_err(|e| e.0)? {
            tests.entry(row.test).or_insert((row.reads, None));
        }
        for row in project::rows::<Row>(&by, &said).map_err(|e| e.0)? {
            let (Some(passed), Some((_, answer))) = (row.passed, tests.get_mut(&row.test)) else { continue };
            *answer = Some(passed && *answer != Some(false));
        }
    }
    let tests: Vec<_> = tests.into_iter().map(|(test, (reads, passed))| (test, reads, passed)).collect();
    let silent = tests.iter().filter(|(_, _, passed)| passed.is_none()).count();
    if silent > MOST {
        return Err(format!("a job was cut: {silent} of {} tests said nothing", tests.len()));
    }
    Ok(OwnRun { at_ms: now_secs.saturating_mul(1000), place, tests })
}

/// A job at this commit, asked for as the project's words say but for their rank: they are for a round of main, and
/// what a release still lacks never goes in front of what main waits for. fab takes one rank, and refused every run
/// that named two.
fn job(launch: &Launch, repo: &Path, place: &Place, words: &[String]) -> Command {
    let mut cmd = Command::new(&launch.fab[0]);
    cmd.args(&launch.fab[1..]).arg("test").arg("--repo").arg(repo).args(["--ref", place.commit.as_str(), "--priority", "background"]);
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--p0" | "--research" => {}
            "--priority" => drop(words.next()),
            _ => drop(cmd.arg(word)),
        }
    }
    cmd.current_dir(repo).stdin(Stdio::null());
    cmd
}

/// The job fab made of what was asked. None: it refused, and nothing ran.
fn job_named(out: &Output) -> Option<String> {
    let named = |raw: &[u8]| String::from_utf8_lossy(raw).split(|c: char| !c.is_ascii_alphanumeric() && c != '_').find(|w| w.starts_with("job_")).map(str::to_owned);
    named(&out.stderr).or_else(|| named(&out.stdout))
}

fn last_words(out: &Output) -> String {
    let (told, said) = (String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    told.lines().chain(said.lines()).rfind(|l| !l.trim().is_empty()).unwrap_or("fab said nothing").to_owned()
}

fn place(repo: &Path, sha: &str) -> Result<Place, String> {
    let ran = crate::export::git_cmd(repo, &["rev-parse", sha, &format!("{sha}^{{tree}}"), &format!("{sha}^1")], None, &[]);
    let said = ran.map_err(|e| e.to_string())?.out_text();
    let [commit, tree, parent] = said.split_whitespace().collect::<Vec<_>>()[..] else { return Err(format!("{sha} is no commit with a parent in {}", repo.display())) };
    let oid = |text: &str| serde_json::from_value(serde_json::Value::from(text)).map_err(|e| format!("{text}: {e}"));
    Ok(Place { commit: oid(commit)?, tree: oid(tree)?, parent: oid(parent)? })
}

/// One job of fab runs them one after the other, each by the project's own command for a single test. What a test prints comes
/// back with a mark before every line, so no line of it can be read as how a test ended, and each
/// prints into a file of its own: a program it left running cannot speak for the next one.
fn run(launch: &Launch, kept: &Kept, repo: &Path, place: &Place, owed: &[Owed]) -> Result<Asked, String> {
    let asks: Vec<&Owed> = owed.iter().flat_map(|o| std::iter::repeat_n(o, if o.was_red { 2 } else { 1 })).collect();
    let quoted = |word: &String| format!("'{}'", word.replace('\'', r"'\''"));
    let mut script = "cd \"$(git rev-parse --show-toplevel)\" || exit 1\n".to_owned();
    for (n, ask) in asks.iter().enumerate() {
        let words = project::command(&kept.project, &ask.check, place).unwrap_or_else(|| vec!["false".to_owned()]);
        script += &format!("said=$(mktemp) || exit 1; ( {} ) >\"$said\" 2>&1; rc=$?; sed 's/^/{PRINTED}/' \"$said\"; rm -f \"$said\"; echo; echo \"{LINE} {n} $rc\"\n", words.iter().map(quoted).collect::<Vec<_>>().join(" "));
    }
    // The job is a test's, or the lints' when they are asked too.
    let of = owed.iter().map(|o| &o.check).max_by_key(|c| match c { Check::Lints => 2, Check::Test(_) => 1, _ => 0 });
    let words = of.map_or(&[][..], |c| if *c == Check::Secrets { &kept.project.job } else { project::job(&kept.project, c) });
    let mut cmd = job(launch, repo, place, words);
    let out = cmd.args(["--", "sh", "-c", &script]).output().map_err(|e| format!("{}: {e}", launch.fab[0]))?;
    // What was never asked is not judged: it is asked again.
    let job = job_named(&out).ok_or_else(|| format!("no job began: {}", last_words(&out)))?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = said.lines();
    let mut answers = BTreeMap::new();
    for (n, ask) in asks.iter().enumerate() {
        let (mut printed, mut ended) = (String::new(), None);
        for line in lines.by_ref() {
            if let Some(of) = line.strip_prefix(PRINTED) {
                printed.extend([of, "\n"]);
            } else if let Some(rc) = line.strip_prefix(&format!("{LINE} {n} ")) {
                ended = Some(rc);
                break;
            }
        }
        let answer = match ended {
            None => Answer::NotAnswered("the job ended before it".to_owned()),
            Some("0") => project::passed(&kept.project, &ask.check, place, &printed),
            Some(_) => Answer::Failed,
        };
        answers.entry(ask.name.clone()).and_modify(|first| if *first == Answer::Passed || answer == Answer::Failed { *first = answer.clone(); }).or_insert(answer);
    }
    Ok(Asked { at: 0, job, answers, were_red: owed.iter().filter(|o| o.was_red).map(|o| o.name.clone()).collect() })
}
