//! What a release has no answer from, or a red one from a test, is asked once more, on its own commit, and `source`
//! reads what was said beside the landing log. The landing asks on the newest head and then goes on: what is lost
//! or fails there under load is never asked again of that commit, and one lost answer of 18,451 kept a release from
//! the public, as did one red of a test that passes alone on most heads of that day. Asked once, then judged: a
//! test that says nothing here either has no answer, and one that fails is red. One that was red has to pass twice,
//! the landing log's own rule after a red. An exit 127 or 128 of a test is no red one: it has no answer here, and
//! one that said by itself that this box cannot tell it is asked once more in a machine of its own
//! ([`OWN_KERNEL`]). A release that no round of main stopped at has no list to lack anything from: its own whole
//! list is asked first, once ([`OwnRun`]), and then it is judged like any other. So no release waits for main to
//! stand still.

use crate::proofs::{self, Launch};
use crate::{source, ReleaseSettings};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_land::answered::OwnRun;
use fleetd_land::kinds::{Answer, Check, Digest, Place, TestId};
use fleetd_land::project::{self, Kept, Row};
use fleetd_land::seams::{Carried, CARRIED_FILE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A release that lacks more than this was never tested as a whole, or is broken, and the next one will be sooner.
pub(crate) const MOST: usize = 40;
const LINE: &str = "release-answer";
const PRINTED: &str = "| ";
/// How a test begins the line that says this box cannot tell it (scripts/land-tests).
const LAND_SKIP: &str = "land-skip: ";
/// Where a test is asked that says this box cannot tell it: fab's small machine of its own, where namespaces are
/// free. No box a round of main may use gives them, so no round ever answers such a test.
const OWN_KERNEL: [&str; 2] = ["--require", "probe=own-kernel"];

/// What one run was told, by the words the stand has for each.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Asked {
    pub(crate) at: u64,
    pub(crate) job: String,
    pub(crate) answers: BTreeMap<String, Answer>,
    /// Those that were red when they were asked: each ran twice, and its answer is the worse of the two.
    #[serde(default)]
    pub(crate) were_red: BTreeSet<String>,
    #[serde(default)]
    exits_told_apart: bool,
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

/// None: this commit was not asked, or what is filed of it may call a test red that only had no answer, so it is asked once
/// more. A record that does not read was asked, and says nothing.
pub(crate) fn asked(global: &Path, sha: &str) -> Option<Asked> {
    filed(global, sha).filter(|said| !said.may_be_misread())
}

/// What the pass looks for before it starts a run: the receipt, but none where [`asked`] does not take it.
pub(crate) fn run_receipt(global: &Path, sha: &str) -> PathBuf {
    let to = receipt(global, sha);
    if asked(global, sha).is_none() && filed(global, sha).is_some() { to.with_extension("again") } else { to }
}

impl Asked {
    fn may_be_misread(&self) -> bool {
        !self.exits_told_apart && self.answers.values().any(|said| *said == Answer::Failed)
    }
}

fn filed(global: &Path, sha: &str) -> Option<Asked> {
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
    let stand = match stand {
        source::Standing::Off => return Err(format!("{sha} is no commit of main that the landing log holds")),
        source::Standing::Listed(stand) if !source::much(&stand) => stand,
        source::Standing::Unlisted | source::Standing::Listed(_) => {
            let begun = begun(global, sha);
            let whole = ask_whole(launch, &kept, &repo, place(&repo, sha)?, now_secs, &begun)?;
            let count = |said: Option<bool>| whole.tests.iter().filter(|(_, _, passed)| *passed == said).count();
            let line = format!("{sha}: {} tests, {} passed, {} failed, {} said nothing", whole.tests.len(), count(Some(true)), count(Some(false)), count(None));
            file(&own_receipt(global, sha), &serde_json::to_vec(&whole).map_err(|e| e.to_string())?)?;
            let _ = fs::remove_file(&begun); // fail-open-allow: the whole list is filed, so nobody reads it again
            return Ok(vec![line]);
        }
    };
    let owed = source::few(&stand).ok_or_else(|| format!("{sha} does not lack from 1 to {MOST} answers that a run may ask"))?;
    let place = place(&repo, sha)?;
    let before = filed(global, sha).filter(Asked::may_be_misread);
    let mut asked = run(launch, &kept, &repo, &place, &owed)?;
    if let Some(before) = before {
        keep_reds(launch, &repo, &before, &mut asked);
    }
    asked.at = now_secs;
    file(&receipt(global, sha), &serde_json::to_vec(&asked).map_err(|e| e.to_string())?)?;
    Ok(asked.answers.iter().map(|(test, said)| format!("{test}: {said:?}")).collect())
}

/// Where the answers of a list that is not all asked yet stay, for the next job of it to go on from.
fn begun(global: &Path, sha: &str) -> PathBuf {
    own_receipt(global, sha).with_extension("begun")
}

/// Each test of a commit with what it reads there, and what it said.
type Told = BTreeMap<TestId, (Option<Digest>, Option<bool>)>;

/// A part whose job was cut is asked this many times in one run: whole, and then what the first job left open.
const PART_ASKS: usize = 2;

/// Every test of this commit, by the project's own commands that list and run a whole part (`tests_parts`), one job
/// after the other. A test that said nothing has no answer. A part that did not list all it has is no list, and
/// nothing of it counts.
fn ask_whole(launch: &Launch, kept: &Kept, repo: &Path, place: Place, now_secs: u64, begun: &Path) -> Result<OwnRun, String> {
    let parts = &kept.project.tests_parts;
    if parts.is_empty() {
        return Err(format!("the row of {} names no tests_parts, so nothing lists a whole commit", kept.project.name));
    }
    project::check_tests_parts(parts).map_err(|e| e.0)?;
    // As a test asked alone is sent, but a part may take as long as in a round of main: the wall of one test cuts it.
    let words = kept.project.jobs.test.as_ref().unwrap_or(&kept.project.job);
    let wall_min = kept.engine.behind.wall_ms.div_ceil(60_000);
    let before = read_regular(begun).ok().and_then(|raw| serde_json::from_slice::<OwnRun>(&raw).ok()).filter(|run| run.place == place); // fail-open-allow: one that does not read holds no answer, and every test is asked
    let mut tests: Told = before.into_iter().flat_map(|run| run.tests).map(|(test, reads, passed)| (test, (reads, passed))).collect();
    let run = |tests: &Told| OwnRun {
        at_ms: now_secs.saturating_mul(1000),
        place: place.clone(),
        tests: tests.iter().map(|(test, (reads, passed))| (test.clone(), reads.clone(), *passed)).collect(),
    };
    let carried = begun.with_extension("carried").join(CARRIED_FILE);
    let mut cut = Vec::new();
    for part in parts {
        let by = format!("the job of {}", part.last().map_or("a part", String::as_str));
        let mut why = None;
        for _ in 0..PART_ASKS {
            let mut cmd = job(launch, repo, &place, words, wall_min);
            // Only a pass is left out: a red one runs again, and stays red.
            let passed = tests.iter().filter_map(|(test, (reads, passed))| Some((test.clone(), reads.as_ref().filter(|_| *passed == Some(true))?.to_string())));
            if let Some(tsv) = (Carried { tests: passed.collect(), ..Carried::default() }).tsv().filter(|_| project::reads_carried(part)) {
                file(&carried, &tsv)?;
                cmd.arg("--input").arg(&carried);
            }
            let out = cmd.arg("--").args(project::splice_lister(part.clone())).output().map_err(|e| format!("{}: {e}", launch.fab[0]))?;
            let Some(job) = job_named(&out) else { return Err(format!("no job began: {}", last_words(&out))) };
            let said = String::from_utf8_lossy(&out.stdout);
            let listed = match project::listed_rows(&by, &said) {
                Ok(listed) => listed,
                Err(e) => {
                    why = Some(format!("{} ({job})", e.0));
                    continue;
                }
            };
            let names: Vec<_> = listed.iter().map(|row| row.test.clone()).collect();
            for row in listed {
                tests.entry(row.test).or_insert((row.reads, None));
            }
            for row in project::rows::<Row>(&by, &said).map_err(|e| e.0)? {
                let (Some(passed), Some((_, answer))) = (row.passed, tests.get_mut(&row.test)) else { continue };
                *answer = Some(passed && *answer != Some(false));
            }
            file(begun, &serde_json::to_vec(&run(&tests)).map_err(|e| e.to_string())?)?;
            let silent = names.iter().filter(|test| tests.get(test).is_some_and(|(_, passed)| passed.is_none())).count();
            why = (silent > MOST).then(|| format!("{by} was cut ({job}): {silent} of its {} tests said nothing", names.len()));
            if why.is_none() {
                break;
            }
        }
        cut.extend(why);
    }
    let _ = fs::remove_dir_all(begun.with_extension("carried")); // fail-open-allow: it is written anew before it is read
    let whole = run(&tests);
    let silent = whole.tests.iter().filter(|(_, _, passed)| passed.is_none()).count();
    if silent > MOST && cut.is_empty() {
        cut.push(format!("{silent} of {} tests said nothing", whole.tests.len()));
    }
    if !cut.is_empty() {
        return Err(format!("{}; the {} answers that came stay, and the next run asks the rest", cut.join("; "), whole.tests.len() - silent));
    }
    Ok(whole)
}

fn file(to: &Path, raw: &[u8]) -> Result<(), String> {
    fs::create_dir_all(to.parent().unwrap_or(to)).map_err(|e| format!("{}: {e}", to.display()))?;
    replace_atomic(to, raw, ReplaceOptions { mode: 0o600 }).map(drop).map_err(|e| format!("{}: {e}", to.display()))
}

/// A job at this commit, asked for as the project's words say but for their rank: they are for a round of main, and
/// what a release still lacks never goes in front of what main waits for. fab takes one rank, and refused every run
/// that named two. `wall_min`, unless 0, stands in place of the words' own wall.
fn job(launch: &Launch, repo: &Path, place: &Place, words: &[String], wall_min: u64) -> Command {
    let mut cmd = Command::new(&launch.fab[0]);
    cmd.args(&launch.fab[1..]).arg("test").arg("--repo").arg(repo).args(["--ref", place.commit.as_str(), "--priority", "background"]);
    if wall_min > 0 {
        cmd.args(["--wall-min", &wall_min.to_string()]);
    }
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--p0" | "--research" => {}
            "--priority" => drop(words.next()),
            "--wall-min" if wall_min > 0 => drop(words.next()),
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

/// The tests are asked in one job; those that said this box cannot tell them, in one more where it can be told.
fn run(launch: &Launch, kept: &Kept, repo: &Path, place: &Place, owed: &[Owed]) -> Result<Asked, String> {
    let all: Vec<&Owed> = owed.iter().collect();
    let (mut job, mut answers) = send(launch, kept, repo, place, &all, &[])?;
    let elsewhere: Vec<&Owed> = owed.iter().filter(|o| answers.get(&o.name).is_some_and(Answer::is_skipped)).collect();
    if !elsewhere.is_empty() {
        // Refused or cut there: the word from here stands, and this commit is not asked again.
        if let Ok((second, told)) = send(launch, kept, repo, place, &elsewhere, &OWN_KERNEL) {
            job = format!("{job} {second}");
            answers.extend(told.into_iter().filter(|(_, said)| matches!(said, Answer::Passed | Answer::Failed)));
        }
    }
    let were_red = owed.iter().filter(|o| o.was_red).map(|o| o.name.clone()).collect();
    Ok(Asked { at: 0, job, answers, were_red, exits_told_apart: true })
}

/// One job of fab runs them one after the other, each by the project's own command for a single test. What a test prints comes
/// back with a mark before every line, so no line of it can be read as how a test ended, and each
/// prints into a file of its own: a program it left running cannot speak for the next one.
fn send(launch: &Launch, kept: &Kept, repo: &Path, place: &Place, owed: &[&Owed], more: &[&str]) -> Result<(String, BTreeMap<String, Answer>), String> {
    let asks: Vec<&Owed> = owed.iter().flat_map(|&o| std::iter::repeat_n(o, if o.was_red { 2 } else { 1 })).collect();
    let quoted = |word: &String| format!("'{}'", word.replace('\'', r"'\''"));
    let mut script = "cd \"$(git rev-parse --show-toplevel)\" || exit 1\n".to_owned();
    for (n, ask) in asks.iter().enumerate() {
        let words = project::command(&kept.project, &ask.check, place).unwrap_or_else(|| vec!["false".to_owned()]);
        script += &format!("said=$(mktemp) || exit 1; ( {} ) >\"$said\" 2>&1; rc=$?; sed 's/^/{PRINTED}/' \"$said\"; rm -f \"$said\"; echo; echo \"{LINE} {n} $rc\"\n", words.iter().map(quoted).collect::<Vec<_>>().join(" "));
    }
    // The job is a test's, or the lints' when they are asked too.
    let of = owed.iter().map(|o| &o.check).max_by_key(|c| match c { Check::Lints => 2, Check::Test(_) => 1, _ => 0 });
    let words = of.map_or(&[][..], |c| if *c == Check::Secrets { &kept.project.job } else { project::job(&kept.project, c) });
    let mut cmd = job(launch, repo, place, words, 0);
    let out = cmd.args(more).args(["--", "sh", "-c", &script]).output().map_err(|e| format!("{}: {e}", launch.fab[0]))?;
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
            Some(rc) => match (&ask.check, rc) {
                (Check::Test(_), "127") => Answer::NotAnswered("no answer from it there (exit 127)".to_owned()),
                (Check::Test(_), "128") => match printed.lines().find_map(|l| l.strip_prefix(LAND_SKIP)) {
                    Some(why) => Answer::skipped(why),
                    None => Answer::NotAnswered("it could not be told there (exit 128)".to_owned()),
                },
                _ => Answer::Failed,
            },
        };
        answers.entry(ask.name.clone()).and_modify(|first| if *first == Answer::Passed || answer == Answer::Failed { *first = answer.clone(); }).or_insert(answer);
    }
    Ok((job, answers))
}

/// What was red before and ran red stays red: only what the old job's own log shows as not told (exit 127 or 128) takes the new
/// word. A log that is gone or cut shows nothing, and then every old red stands.
fn keep_reds(launch: &Launch, repo: &Path, before: &Asked, asked: &mut Asked) {
    let mut cmd = Command::new(&launch.fab[0]);
    cmd.args(&launch.fab[1..]).args(["job", "log", &before.job]).current_dir(repo).stdin(Stdio::null());
    let log = cmd.output().ok().filter(|out| out.status.success()).map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    let cleared = untold_tests(before, &log);
    for (name, said) in &before.answers {
        if *said == Answer::Failed && !cleared.contains(name.as_str()) {
            asked.answers.insert(name.clone(), Answer::Failed);
        }
    }
}

/// The old receipt kept only the worse exit. Account for every attempt, including the second run of a red test.
/// A skip names no part or program: it is evidence only when exactly one test in this job has that name.
fn untold_tests<'a>(before: &'a Asked, log: &str) -> BTreeSet<&'a str> {
    let tests: Vec<_> = before.answers.keys().filter_map(|name| match fleetd_land::answered::check_named(name)? {
        Check::Test(id) => Some((name.as_str(), id)),
        _ => None,
    }).collect();
    let mut attempts = BTreeMap::<&str, Vec<bool>>::new();
    let mut failed = BTreeSet::new();
    let mut block = Vec::new();
    let mut next = 0;
    for line in log.lines() {
        if let Some(of) = line.strip_prefix(PRINTED) {
            failed.extend(of.strip_prefix("land-tests: failed "));
            block.push(of);
        } else if let Some(end) = line.strip_prefix(LINE) {
            let Some(rc) = end.strip_prefix(&format!(" {next} ")) else { return BTreeSet::new() };
            next += 1;
            let mut names = tests.iter().filter(|(name, id)| block.iter().any(|line| match rc {
                "127" => line.strip_prefix("land-tests: no answer from ") == Some(*name),
                "128" => line.strip_prefix(LAND_SKIP).and_then(|s| s.split_whitespace().next()) == Some(id.name()),
                "0" => line.strip_prefix("land-tests: passed ") == Some(*name),
                _ => false,
            }));
            if let (Some((name, _)), None) = (names.next(), names.next()) {
                attempts.entry(*name).or_default().push(rc != "0");
            }
            block.clear();
        }
    }
    if next != before.answers.len() + before.were_red.len() { return BTreeSet::new(); }
    attempts.into_iter().filter_map(|(name, runs)| {
        let expected = if before.were_red.contains(name) { 2 } else { 1 };
        (runs.len() == expected && runs.contains(&true) && !failed.contains(name)).then_some(name)
    }).collect()
}
