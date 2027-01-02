//! It holds no checkout: the repo it reads is `fire.repo`. It lands nothing; what of a proven patch may go in by itself, cure_land.rs says.

use crate::fire::{FireConfig, FireHome, StepAnswer};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

pub use crate::cure_fab::{
    bridge_path, job_exit, job_id_in, Enter, EnterAsk, Entered, Fab, FabCli, LandRed, ProofAsk, Proved,
    TryAsk, TryOut, WithEngine, ANSWER_S, BRIDGE_MJS, LATE_S, TOO_LATE,
};
pub(crate) use crate::cure_fab::{
    cured_at, git, run_bounded, seat_of, text_at, LAST_S, LOOKS, LOOK_S, NO_LOOK, PROOF_S,
};
pub use crate::cure_context::{build_context, Context, SYSTEM};
pub(crate) use crate::cure_context::{
    cap, failures, guards, is_path_char, lane_diff, named_paths, short_error, system, window, window_in, WORDS,
};
#[cfg(test)]
use crate::cure_context::shown;
pub use crate::cure_judge::{parse_answer, read_first, weakens_a_test, Answer};
pub(crate) use crate::cure_judge::{all_remove, is_test_path, prose, reading, strays, FENCE};

fn placed(patch: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<Vec<(String, String)>> {
    let mut files: Vec<(String, String)> = Vec::new();
    for crate::cure_edits::Hunk { path, lines: hunk, .. } in crate::cure_edits::hunks(patch) {
        let text = match files.iter().find(|(p, _)| p == path) { Some((_, text)) => text.clone(), None => read(path)? };
        let lines: Vec<&str> = text.split('\n').collect();
        let old: Vec<&str> = hunk.iter().filter(|l| l.starts_with([' ', '-'])).map(|l| l[1..].trim_end()).filter(|l| !l.is_empty()).collect();
        let gone = hunk.iter().any(|l| l.starts_with('-') && !l[1..].trim().is_empty());
        // Where each old line stands when the first of them stands here.
        let fits = |from: usize| -> Option<Vec<usize>> {
            let mut next = (from..lines.len()).filter(|&n| !lines[n].trim().is_empty());
            old.iter().map(|o| next.next().filter(|&n| lines[n].trim_end() == *o)).collect()
        };
        let mut there = (0..lines.len()).filter(|&n| gone && lines[n].trim_end() == *old.first().unwrap_or(&"")).filter_map(fits);
        let (at, None) = (there.next()?, there.next()) else { return None };
        let mut out: Vec<&str> = lines[..at[0]].to_vec();
        let (mut nth, mut took) = (0, false);
        for l in &hunk {
            let (sign, rest) = l.split_at_checked(1).unwrap_or((" ", ""));
            match sign {
                "+" => out.push(rest),
                " " | "-" if !rest.trim().is_empty() => {
                    let from = if nth == 0 { at[0] } else { at[nth - 1] + 1 };
                    // An empty line goes with the lines around it, and stays beside one that stays.
                    if !(took && sign == "-") {
                        out.extend(&lines[from..at[nth]]);
                    }
                    took = sign == "-";
                    if !took {
                        out.push(lines[at[nth]]);
                    }
                    nth += 1;
                }
                _ => {}
            }
        }
        out.extend(&lines[at.last()? + 1..]);
        let text = out.join("\n");
        match files.iter_mut().find(|(p, _)| p == path) { Some((_, had)) => *had = text, None => files.push((path.to_owned(), text)) }
    }
    (!files.is_empty()).then_some(files)
}

/// The index as the tip's tree with these files in it.
fn with_files(repo: &Path, tip: &str, files: &[(String, String)], dir: &Path, index: &Path) -> Result<String, String> {
    let env = [("GIT_INDEX_FILE", index)];
    git(repo, &["read-tree", tip], &env)?;
    for (k, (path, text)) in files.iter().enumerate() {
        let part = dir.join(format!("placed-{k}.txt"));
        crate::atomic_write(&part, text.as_bytes(), true).map_err(|e| format!("the patch did not write: {e}"))?;
        let blob = git(repo, &["hash-object", "-w", "--no-filters", &part.to_string_lossy()], &[])?;
        let _ = std::fs::remove_file(&part);
        let mode = git(repo, &["ls-tree", "--format=%(objectmode)", tip, "--", path], &[])?;
        git(repo, &["update-index", "--cacheinfo", &format!("{},{},{path}", mode.trim(), blob.trim())], &env)?;
    }
    Ok(String::new())
}

/// An answer in edits as git's own diff of the tip. None: it holds no edit.
fn of_edits(repo: &Path, tip: &str, answer: &str, dir: &Path) -> Option<Result<String, String>> {
    let files = crate::cure_edits::made(answer, &|path| text_at(repo, tip, path))?;
    let index = dir.join("cure.index");
    let diff = files.and_then(|files| {
        with_files(repo, tip, &files, dir, &index)?;
        git(repo, &["diff", "--cached", "--full-index", "--no-renames", tip], &[("GIT_INDEX_FILE", index.as_path())])
    });
    let _ = std::fs::remove_file(&index);
    Some(diff.map_err(|why| format!("the patch does not apply to the tip: {why}")))
}

/// The patch as git makes it: the model's diff applied to the tip's tree in a scratch index (its hunk counts
/// recounted), and git's own diff of the tip against that tree. Err is git's words when it does not apply.
pub fn canonical_patch(repo: &Path, tip: &str, patch: &str, dir: &Path) -> Result<String, String> {
    let answer = dir.join("answer.diff");
    crate::atomic_write(&answer, patch.as_bytes(), true).map_err(|e| format!("the patch did not write: {e}"))?;
    let index = dir.join("cure.index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    git(repo, &["read-tree", tip], &env)?;
    let answer_s = answer.to_string_lossy().into_owned();
    // A model that has the lines right often miscopies the space before one or a word of a comment beside it: git may
    // match those looser.
    let strict = ["apply", "--cached", "--recount", "--whitespace=nowarn"];
    let mut loose = false;
    let removes = all_remove(patch);
    let applied = git(repo, &[&strict[..], &[&answer_s]].concat(), &env).or_else(|why| {
        loose = true;
        git(repo, &[&strict[..], &["--ignore-whitespace", &answer_s]].concat(), &env).or_else(|_| {
            if removes { git(repo, &[&strict[..], &["--ignore-whitespace", "-C1", &answer_s]].concat(), &env).map_err(|_| why) } else { Err(why) }
        })
    });
    let mut by_lines = false;
    let applied = applied.or_else(|why| {
        let files = placed(patch, &|path| text_at(repo, tip, path)).ok_or(why)?;
        by_lines = true;
        with_files(repo, tip, &files, dir, &index)
    });
    let tree = applied.and_then(|_| git(repo, &["write-tree"], &env));
    let _ = std::fs::remove_file(&index);
    let tree = tree.map_err(|why| format!("the patch does not apply to the tip: {why}"))?;
    let tree = tree.trim();
    let raw = git(repo, &["diff-tree", "-r", "--raw", "--no-renames", tip, tree], &[])?;
    for line in raw.lines() {
        let Some((meta, path)) = line.split_once('\t') else { continue };
        let new_mode = meta.split_whitespace().nth(1).unwrap_or_default();
        if !matches!(new_mode, "000000" | "100644" | "100755") {
            return Err(format!("the patch writes non-regular mode {new_mode} at {path}: a cure only edits regular files"));
        }
    }
    let out = git(repo, &["diff", "--full-index", "--no-renames", tip, tree], &[])?;
    if out.trim().is_empty() {
        return Err("the patch changes nothing".into());
    }
    if let Some((path, at)) = (!by_lines && (loose || !removes)).then(|| strays(patch, &out)).flatten() {
        return Err(format!("the patch does not apply to the tip: the lines beside its change in {path} are not the tip's where it says; they are only like those near line {at}"));
    }
    if out.lines().any(|l| l.starts_with("Binary files ") && l.ends_with(" differ")) {
        return Err("the patch carries a binary diff: a cure only makes readable text changes".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------------
// One cure: context, step, checks, proof.
// ---------------------------------------------------------------------------------------------------------------------

/// A cure's end: a proven patch, a plain no the author is told, or a box that cannot cure at all (no repo, no bridge,
/// no model endpoint, the model down), recorded but told to nobody, since it says nothing about the author's red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// `on`: the main it was proven on. Empty: on the tip alone.
    Patch { patch: String, job: String, red_job: String, on: String },
    No(String),
    Unready(String),
    /// fire.cure_red went off while the cure ran: no end at all. The red stays due and goes on when it is on again.
    Held,
}

/// What one cure reads besides its red: the settings' answers, the Fab it asks, and the bridge.
pub struct CureEnv<'a> {
    /// `fire.repo`: the checkout the lane's tip is read from and its proof jobs ship from.
    pub repo: String,
    /// The seat's own local proxy `fire.cure_model` names, asked as a runner; Err is why there is none.
    pub door: Result<crate::superfan::SeatDoor, String>,
    pub bridge: Result<PathBuf, String>,
    /// The budget and the day's cap the request is held to (`fire.budget_*`, `fire.cures_per_day`).
    pub(crate) cfg: FireConfig,
    pub fab: &'a dyn Fab,
    /// `fire.proof_fast_speed`, as ProofAsk takes it.
    pub fast: String,
    /// `fire.prove_in_rooms`: a patch for what did not compile is proven by the landing engine first.
    pub rooms: bool,
    pub home: &'a FireHome,
    /// The landing engine's stores of this repo's projects: a change it judged is there merged onto main.
    pub stores: Vec<PathBuf>,
    /// Main as it is now, by the landing engine's log, and the store that has it.
    pub main: &'a dyn Fn() -> Option<(PathBuf, String)>,
    /// Tells the red's author that a cure is tried and answers when its end is due, in epoch seconds; told once, however often asked.
    pub begin: &'a dyn Fn() -> u64,
    /// Tells him at that time that his patch is written and its proof still runs; told once, however often asked.
    pub late: &'a (dyn Fn() + Sync),
    /// Whether main's red is over by now: no proof is spent on it then.
    pub over: &'a dyn Fn() -> bool,
    /// `fire.cure_red` as it reads now: off holds a cure that runs, too.
    pub on: &'a dyn Fn() -> bool,
}

/// Does the work, and says so once it takes longer than this.
fn or_late<T>(within: u64, late: &(dyn Fn() + Sync), work: impl FnOnce() -> T) -> T {
    // Late already: said before the work, for a thread that starts slowly would come after its end and say nothing.
    if within == 0 {
        late();
        return work();
    }
    let (done, ended) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || {
            if ended.recv_timeout(Duration::from_secs(within)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                late();
            }
        });
        let got = work();
        drop(done);
        got
    })
}

fn note(home: &FireHome, id: &str, kind: &str, payload: Value) {
    let _ = home.record_event(id, kind, payload, crate::now_secs());
}

/// The longest answer a cure asks for: a whole patch and its reason. Its price is in every request's.
const MAX_ANSWER_TOKENS: u64 = 4096;
const LONG_ANSWER_TOKENS: u64 = 8192;
pub(crate) const MANY_ERRORS: usize = 8;

/// Characters to one token, for pricing a prompt before any endpoint has counted it: the measured divisor
/// fleetd-front's contextloop.rs uses, low enough that code and logs are not under-priced.
const CHARS_PER_TOKEN: f64 = 2.7;

/// The ledger kind of a cure's one model request, written before it is sent.
const REQUEST: &str = "request";

/// The ledger kind of a cure held because fire.cure_red went off: `at` says before which step, `no` the first answer when that step is the look.
pub(crate) const HELD: &str = "cure_held";

/// Held over the count and the `request` event it admits, so cures running together cannot pass the cap together.
static ADMIT: Mutex<()> = Mutex::new(());

/// The shortest answer a request after a look is worth asking for; the first is always priced at the longest.
const LEAST_LATER_TOKENS: u64 = 2048;

/// The cures that asked the model since `day`, and how many of today's cure ledgers do not read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CuresToday {
    pub asked: u64,
    pub unread: u64,
}

/// Count the day's cures from their own ledgers, but for `own`. The fire home also keeps thousands of other trajectories,
/// most in an older form, so no `record.json` is opened: a cure's folder is named `land-`, its ledger is opened only when
/// it was written since `day`, and one that does not read then is counted apart.
pub fn cures_today(home: &FireHome, day: u64, own: &str) -> Result<CuresToday, String> {
    let mut count = CuresToday::default();
    for entry in std::fs::read_dir(home.root().join("traj")).map_err(|e| format!("readdir traj: {e}"))? {
        let Ok(entry) = entry else {
            count.unread += 1;
            continue;
        };
        let Some(id) = entry.file_name().to_str().filter(|n| n.starts_with("land-") && *n != own).map(str::to_owned) else { continue };
        match std::fs::metadata(entry.path().join("log.jsonl")).and_then(|m| m.modified()) {
            Ok(at) if at.duration_since(std::time::UNIX_EPOCH).is_ok_and(|d| d.as_secs() < day) => {}
            Ok(_) => match home.log_ledger(&id).verify_and_read() {
                Ok(events) => count.asked += u64::from(events.iter().any(|e| e.kind == REQUEST && e.ts >= day)),
                Err(_) => count.unread += 1,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => count.unread += 1,
        }
    }
    Ok(count)
}

/// Admit one model request on the trajectory `id` and answer the longest answer it may ask, or say which setting refuses it.
fn admit(home: &FireHome, id: &str, cfg: &FireConfig, arm: &str, prompt: &str, (later, longest): (bool, u64)) -> Result<u64, Verdict> {
    let unread = |e: String| Verdict::Unready(format!("the cure's own record does not read: {e}"));
    let events = home.log_ledger(id).verify_and_read().map_err(|e| unread(e.to_string()))?;
    let count = |e: &crate::fire::SealedEntry, key: &str| e.payload[key].as_u64().unwrap_or(0);
    let used: u64 = events
        .iter()
        .filter(|e| e.kind == "step")
        .map(|e| cfg.weighted_tokens(count(e, "prompt_tokens"), count(e, "completion_tokens")))
        .fold(0u64, u64::saturating_add);
    let prompt_tokens = ((prompt.chars().count() + SYSTEM.chars().count()) as f64 / CHARS_PER_TOKEN).ceil() as u64;
    let left = cfg.budget_tokens.saturating_sub(used.saturating_add(prompt_tokens)) as f64 / cfg.budget_output_weight;
    let answer = if later { (left as u64).clamp(LEAST_LATER_TOKENS, longest) } else { longest };
    let price = used.saturating_add(cfg.weighted_tokens(prompt_tokens, answer));
    if price > cfg.budget_tokens {
        return Err(Verdict::No(format!(
            "over budget, so no model was asked: {used} used, about {prompt_tokens} prompt tokens and an answer of up to {answer} weigh {price} > fire.budget_tokens ({})",
            cfg.budget_tokens
        )));
    }
    let now = crate::now_secs();
    let day = now - now % 86_400;
    let _held = ADMIT.lock().unwrap_or_else(|e| e.into_inner());
    let uncounted = |e: String| Verdict::Unready(format!("the cures already run cannot be counted: {e}"));
    let own: Vec<u64> = events.iter().filter(|e| e.kind == REQUEST).map(|e| e.ts).collect();
    if own.len() as u64 >= crate::fire::BUDGET_REQUESTS {
        return Err(Verdict::No(format!("budget exhausted: {} >= request budget ({})", own.len(), crate::fire::BUDGET_REQUESTS)));
    }
    // A ledger that does not read counts as a cure: it can close the cap early, never open it, and stops no cure under it.
    let mut today = CuresToday::default();
    if !own.iter().any(|ts| *ts >= day) {
        today = cures_today(home, day, id).map_err(uncounted)?;
        if today.asked.saturating_add(today.unread) >= cfg.cures_per_day {
            return Err(Verdict::No(format!(
                "the day's cap is reached, so no model was asked: {} cures since 00:00 UTC and {} cure ledgers that do not read >= fire.cures_per_day ({})",
                today.asked, today.unread, cfg.cures_per_day
            )));
        }
    }
    home.record_event(id, REQUEST, json!({"asked": arm, "prompt_tokens_est": prompt_tokens, "max_tokens": answer, "price": price, "cures_today": today.asked, "unread": today.unread}), now)
        .map(|_| answer)
        .map_err(|(_, why)| Verdict::Unready(format!("the request did not record: {why}")))
}

/// The model maker's own effort levels, from the one a cure begins at: a request whose whole answer went to
/// thinking is made again at the next one.
const EFFORTS: [&str; 2] = ["low", "none"];

/// The step: the request on the bridge's stdin, its JSON answer read back.
fn step(bridge: &Path, door: &crate::superfan::SeatDoor, (system, prompt): (&str, &str), (most, within): (u64, u64), effort: &str, id: &str) -> Result<Value, String> {
    let request = json!({"url": door.url, "key": door.key, "runner": id, "model": door.model, "system": system, "prompt": prompt, "max_tokens": most, "effort": effort, "timeout_s": within.min(240)});
    let StepAnswer { answer, failure } = crate::fire::run_step(bridge, &request.to_string());
    if !failure.is_empty() {
        return Err(failure);
    }
    let line = answer.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    serde_json::from_str::<Value>(line)
        .map_err(|_| format!("no answer: {} wrote no JSON line ({})", bridge.display(), answer.chars().take(200).collect::<String>()))
}

/// About twelve thousand tokens, what one round of looks may add to the request. At 16,000 a range of 170 lines came back as 85,
/// and the next look asked for the other half.
const LOOK_CHARS: usize = 40_000;

/// What git grep finds for a look's words at the tip. "a|b" means either one to who writes it, and a basic expression finds nothing for it.
pub(crate) fn grep_at(repo: &Path, tip: &str, words: &str, folder: &str) -> String {
    let find = |kind: &str, words: &str| git(repo, &["grep", "-n", "-I", kind, "-e", words, tip, "--", folder], &[]).unwrap_or_default();
    let either = words.replace("\\|", "").contains('|');
    let found = if either { find("-E", words) } else { find("-G", words) };
    if either && found.is_empty() { find("-G", &words.replace('|', "\\|")) } else { found }
}

/// The lines `from..=to` of a file, numbered, whole lines while they fit in `most`, with where they stand in the file.
fn lines_of(text: &str, from: usize, to: usize, most: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let (from, to) = (from.clamp(1, lines.len().max(1)), to.min(lines.len()));
    let mut out = String::new();
    let mut last = from - 1;
    for (k, line) in lines.iter().enumerate().take(to).skip(from - 1) {
        if out.len() + line.len() + 8 > most {
            break;
        }
        out.push_str(&format!("{}: {line}\n", k + 1));
        last = k + 1;
    }
    format!("(lines {from} to {last} of {})\n{out}", lines.len())
}

/// The tree of the tip with `patch` in.
pub(crate) fn patched(repo: &Path, tip: &str, patch: &Path, dir: &Path) -> Result<String, String> {
    let index = dir.join("proof.index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    let tree = git(repo, &["read-tree", tip], &env)
        .and_then(|_| git(repo, &["apply", "--cached", "--whitespace=nowarn", &patch.to_string_lossy()], &env))
        .and_then(|_| git(repo, &["write-tree"], &env));
    let _ = std::fs::remove_file(&index);
    tree.map(|t| t.trim().to_owned())
}

/// A commit under no name, so no lane has it. The same tree on the same parent is the same commit, and a proof of it the same job.
pub(crate) fn made(repo: &Path, tree: &str, parent: &str) -> Result<String, String> {
    made_as(repo, tree, parent, 1_767_225_600, "a patch that is tried and lands nothing")
}

/// The same with its own words, at a time that does not change when it is made again.
pub(crate) fn made_as(repo: &Path, tree: &str, parent: &str, at: i64, words: &str) -> Result<String, String> {
    let at = format!("@{at} +0000");
    let args = ["-c", "user.name=cure-a-red", "-c", "user.email=cure-a-red@localhost", "commit-tree", tree, "-p", parent, "-m", words];
    git(repo, &args, &[("GIT_AUTHOR_DATE", Path::new(&at)), ("GIT_COMMITTER_DATE", Path::new(&at))]).map(|c| c.trim().to_owned())
}

/// Main as it is now with the red's change and the patch in: what the door will judge. Ok(None): main is not known
/// here. Err: main no longer takes it, and why.
pub(crate) fn on_main(red: &LandRed, judged: bool, (repo, patch): (&Path, &str), main: Option<(PathBuf, String)>, program: &OsStr) -> Result<Option<(String, String)>, String> {
    let Some((store, head)) = main else { return Ok(None) };
    let in_main = red.lane.starts_with(crate::resident::MAIN) && !red.lane.starts_with(crate::resident::OUT);
    // What the change is measured from: nothing for one that main has, main before it for one the engine merged there.
    let base = if in_main {
        red.tip.clone()
    } else if judged || red.lane.starts_with(crate::resident::OUT) {
        red.base.clone()
    } else {
        String::new()
    };
    let merged = |commit: &str| {
        brought(repo, &head, std::slice::from_ref(&store)).then_some(())?;
        let base = if base.is_empty() { git(repo, &["merge-base", &head, commit], &[]).ok()?.trim().to_owned() } else { base.clone() };
        merge_over_base(repo, program, &head, commit, &base)
    };
    let on = format!("main at {}", head.chars().take(12).collect::<String>());
    match merged(patch) {
        Some(Ok(tree)) => Ok(made(repo, &tree, &head).ok().map(|commit| (commit, on))),
        Some(Err(files)) if merged(&red.tip).is_some_and(|m| m.is_err()) => Err(format!("{on} no longer takes your change itself ({files}): merge main into your lane first")),
        Some(Err(files)) => Err(format!("{on} no longer takes the patch: it has other lines there now ({files})")),
        None => Ok(None),
    }
}

/// `head` and `commit` merged as main would take them, over `base`: the tree, or the files that clash.
fn merge_over_base(repo: &Path, program: &OsStr, head: &str, commit: &str, base: &str) -> Option<Result<String, String>> {
    let side = |of: &str| -> Option<String> {
        let tree = git(repo, &["rev-parse", "--verify", &format!("{of}^{{tree}}")], &[]).ok()?.trim().to_owned();
        made(repo, &tree, base).ok()
    };
    let (left, right) = (side(head)?, side(commit)?);
    let mut cmd = Command::new(program);
    cmd.arg("-C").arg(repo).args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &left, &right]).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let got = run_bounded(&mut cmd, None, Duration::from_secs(60), 1 << 20).ok()?;
    let text = got.out_text();
    let mut lines = text.lines().map(str::to_owned);
    let tree = lines.next()?;
    match got.code() {
        Some(0) => Some(Ok(tree)),
        Some(1) => Some(Err(lines.filter(|l| !l.is_empty()).take(5).collect::<Vec<_>>().join(", "))),
        _ => None,
    }
}

/// Whether this patch, proven before the change behind the red was named, still goes onto main with that change.
pub(crate) fn still_fits(red: &LandRed, repo: &Path, patch: &Path, dir: &Path, main: Option<(PathBuf, String)>, program: &OsStr) -> bool {
    patched(repo, &red.tip, patch, dir).and_then(|tree| made(repo, &tree, &red.tip)).is_ok_and(|commit| on_main(red, false, (repo, &commit), main, program).is_ok())
}

/// How long the landing engine is waited for: a room to spare within 20 s, then nine of ten type checks there took 93 s or less.
const TRY_S: u64 = 110;

/// The proof of a patch for what did not compile, where every change is checked as it comes in: the whole tree on
/// main as it is now, in a warm room. There it took 27 to 37 s at the middle of 2,552 checks, as a job of its own
/// 147 s.
fn in_a_room(red: &LandRed, repo: &Path, commit: &str, env: &CureEnv<'_>, left: u64) -> Result<Proved, String> {
    let has = |store: &&PathBuf| git(store, &["cat-file", "-e", &format!("{}^{{commit}}", red.tip)], &[]).is_ok();
    let project = env.stores.iter().find(has).and_then(|s| s.file_name()?.to_str()).ok_or("no landing engine judged this tree")?;
    let tried = env.fab.try_out(&TryAsk { project, from: repo, commit, by: &red.seat, wait: Duration::from_secs(left.min(TRY_S)) })?;
    let builds = tried.builds.ok_or_else(|| tried.line.clone())?;
    Ok(Proved { job: tried.file, exit: Some(i32::from(!builds)), said: tried.line, ended_unsure: false })
}

/// A run by the name its reader can look it up with: a room's is the file that holds what it printed.
pub(crate) fn run_name(job: &str) -> String {
    match job {
        "" => "Fab job none".into(),
        file if file.starts_with('/') => format!("the landing engine's own check ({file})"),
        job => format!("Fab job {job}"),
    }
}

/// The json file a patch leaves unreadable, in the parser's words: seen in a second, where a proof of it takes a
/// minute. A file that did not read before is not the patch's.
fn broken_json(repo: &Path, tip: &str, patch: &str, dir: &Path) -> Option<String> {
    let files: Vec<&str> = patch.lines().filter_map(|l| l.strip_prefix("+++ b/")).filter(|p| p.ends_with(".json")).collect();
    let at = dir.join("json.diff");
    if files.is_empty() || crate::atomic_write(&at, patch.as_bytes(), true).is_err() {
        return None;
    }
    let tree = patched(repo, tip, &at, dir).ok()?;
    let fault = |tree: &str, path: &str| git(repo, &["show", &format!("{tree}:{path}")], &[]).ok().and_then(|t| serde_json::from_str::<Value>(&t).err().map(|e| (t, e)));
    files.into_iter().find_map(|path| {
        let (text, e) = fault(&tree, path).filter(|_| fault(tip, path).is_none())?;
        Some(format!("with the patch in, {path} is no json: {e}\n{}", window(&text, Some(e.line()), 6)))
    })
}

/// One round of looks at the tip, as the model asked them (a file, a range of its lines, a
/// grep: the looks a cure had before the port): what each shows, and the looks themselves. A path the tip does not hold says so, with the paths it may have meant.
fn looks(repo: &Path, tip: &str, ctx: &Context, asked: &[&String]) -> String {
    let blob = |p: &str| git(repo, &["cat-file", "-t", &format!("{tip}:{p}")], &[]).is_ok_and(|t| t.trim() == "blob");
    let share = LOOK_CHARS / asked.len().max(1);
    let mut held: Option<Vec<String>> = None;
    let mut out = String::new();
    for ask in asked {
        if let Some(rest) = ask.strip_prefix("grep:") {
            let (words, folder) = rest.rsplit_once('@').filter(|(w, f)| !w.is_empty() && f.chars().all(is_path_char)).unwrap_or((rest, "."));
            let folder = if folder.is_empty() { "." } else { folder };
            let found = grep_at(repo, tip, words, folder);
            let found: String = found.lines().filter_map(|l| l.split_once(':')).map(|(_, l)| l.chars().take(240).collect::<String>() + "\n").collect();
            let found = if found.is_empty() { "nothing\n".to_owned() } else { cap(&found, share) };
            out.push_str(&format!("--- {ask} ---\n{found}\n"));
            continue;
        }
        // A name asked for in the words of a tool it does not have.
        if let Some(name) = ask.split_once(" def ").or_else(|| ask.split_once(" refs ")).map(|(_, n)| n.trim()).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            let found: String = grep_at(repo, tip, &format!("\\b{name}\\b"), ".").lines().filter_map(|l| l.split_once(':')).map(|(_, l)| l.chars().take(240).collect::<String>() + "\n").collect();
            out.push_str(&format!("--- {ask} ---\n{}\n", cap(&found, share)));
            continue;
        }
        let (path, at) = match ask.rsplit_once(':') {
            Some((path, at)) if at.starts_with(|c: char| c.is_ascii_digit()) => (path, Some(at)),
            _ => (ask.as_str(), None),
        };
        let path = path.trim_start_matches("./");
        let named = blob(path).then(|| path.to_owned());
        let named = named.or_else(|| named_paths(std::slice::from_ref(ask), "", &ctx.changed, &blob).into_iter().next().map(|(p, _)| p));
        let mut near = Vec::new();
        if named.is_none() {
            let all = held.get_or_insert_with(|| {
                git(repo, &["ls-tree", "-r", "--name-only", tip], &[]).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
            });
            near = all.iter().filter(|p| p.starts_with(path) || p.ends_with(&format!("/{path}"))).take(30).cloned().collect();
        }
        let Some(path) = named.or_else(|| (near.len() == 1).then(|| near[0].clone())) else {
            let near = if near.is_empty() { "nothing near it".to_owned() } else { near.join("\n") };
            out.push_str(&format!("--- {ask}: the tip holds no such file; it holds ---\n{near}\n"));
            continue;
        };
        let Ok(text) = git(repo, &["show", &format!("{tip}:{path}")], &[]) else { continue };
        let mut ends = at.unwrap_or_default().split('-').filter_map(|n| n.trim().parse::<usize>().ok());
        let shown = match (ends.next(), ends.next()) {
            _ if text.len() + 8 * text.lines().count() <= share => lines_of(&text, 1, usize::MAX, share),
            (Some(from), Some(to)) => lines_of(&text, from, to, share),
            (Some(line), None) => window_in(&text, Some(line), 200, share),
            // A file too long to show whole: around the lane's first change in it, else around the first line with a name of
            // the red's, else its top.
            _ => {
                let diff = git(repo, &["diff", "-U0", &ctx.merge_base, tip, "--", &path], &[]).unwrap_or_default();
                let line = diff.lines().find(|l| l.starts_with("@@ ")).and_then(|l| l.split('+').nth(1)?.split([',', ' ']).next()?.parse::<usize>().ok())
                    .or_else(|| text.lines().position(|l| ctx.names.iter().any(|n| l.contains(n.as_str()))).map(|k| k + 1));
                match line {
                    Some(line) => format!("(of {} lines)\n{}", text.lines().count(), window_in(&text, Some(line), 200, share)),
                    None => lines_of(&text, 1, usize::MAX, share),
                }
            }
        };
        out.push_str(&format!("--- {path} at the tip ---\n{shown}\n"));
    }
    out
}

/// The reds rerun alone on one tree: a test by its name in its own test binary, and it must have run and passed; a Go test by
/// the landing engine's own runner of one; a part that does not compile by the compiler. None when a red has no such command: the failing job's own command proves it then.
pub fn reds_alone(red: &LandRed) -> Option<Vec<String>> {
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'));
    let mut tests: BTreeMap<(String, String), Vec<&str>> = BTreeMap::new();
    let mut parts: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let (mut workspace, mut beside) = (false, false);
    // A Go test, of a module or of checks: its program is a package's path, which no cargo target can be named.
    let mut others: BTreeMap<(String, &str), Vec<&str>> = BTreeMap::new();
    for id in &red.ids {
        let (target, rest) = id.split_once(':')?;
        if target == "types" {
            // The engine names a part by its folder, and one that holds them all when a manifest changed.
            match rest.strip_prefix("rust/crates/").filter(|p| plain(p)) {
                Some(part) => { parts.insert(part); }
                None if matches!(rest, "rust" | ".") => workspace = true,
                // A file outside every part that some part reads (a ledger, a rule): the engine compiles them all for it.
                None if !rest.starts_with("rust/") => beside = true,
                None => return None,
            }
            continue;
        }
        let (file, name) = rest.split_once("::")?;
        let part = if file == "src/lib.rs" { target.replace('_', "-") } else { file.strip_prefix("rust/crates/")?.split_once("/tests/")?.0.to_owned() };
        if !plain(target) {
            let quoted = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || " _:-./()".contains(c));
            if ![name, target, &part].into_iter().all(quoted) {
                return None;
            }
            others.entry((part, target)).or_default().push(name);
            continue;
        }
        if ![name, &part].into_iter().all(plain) {
            return None;
        }
        let of = if file == "src/lib.rs" { "--lib".to_owned() } else { format!("--test {target}") };
        tests.entry((part, of)).or_default().push(name);
    }
    let mut steps: Vec<String> = tests.iter().map(|((part, of), names)| format!("red_tests {part} '{of}' {}", names.join(" "))).collect();
    // Many of one program in one run: a program that does not build has them all red, and one by one they outlast the cure.
    steps.extend(others.iter().map(|((part, program), names)| {
        let one = if names.len() == 1 { "--one " } else { "" };
        format!("python3 scripts/land-tests {one}'{part}' '{program}' '{}'", names.join("' '"))
    }));
    if beside && !workspace && parts.is_empty() {
        return None;
    }
    if workspace || beside {
        steps.push("cd rust && cargo check --locked --all-targets --workspace".to_owned());
    } else if !parts.is_empty() {
        let flags: String = parts.iter().map(|p| format!(" -p {p}")).collect();
        steps.push(format!("cd rust && cargo check --locked --all-targets{flags}"));
    }
    // Only a proof that runs tests carries their function: fab reads a command by the programs in it, and a type check
    // that names cargo test anywhere is a test run to it, which recompiles every crate whole (job.incremental, check=on).
    let head = if tests.is_empty() { "" } else { RED_TESTS };
    let script = format!("{head}rc=0
{}
exit $rc", steps.iter().map(|s| format!("( {s} ) || rc=1")).collect::<Vec<_>>().join("
"));
    (!steps.is_empty()).then(|| vec!["bash".into(), "-c".into(), script])
}

/// Parts the compiler refused, proven by the compiler alone on them and on what the patch touches, with all their
/// tests. Whether the others still compile the door asks of every change, in a warm room, as it comes in again.
/// None where the engine's run names no such part or the patch leaves the parts' folders: all of them then.
fn compiled_alone(red: &LandRed, log: &str, patch: &str) -> Option<Vec<String>> {
    let mut parts: std::collections::BTreeSet<&str> = log.lines().filter_map(|l| Some(l.split_once("could not compile `")?.1.split_once('`')?.0)).collect();
    if parts.is_empty() {
        return None;
    }
    for line in patch.lines().filter_map(|l| l.strip_prefix("diff --git a/")) {
        parts.insert(line.split_once(" b/")?.1.strip_prefix("rust/crates/")?.split_once('/')?.0);
    }
    reds_alone(&LandRed { ids: parts.iter().map(|p| format!("types:rust/crates/{p}")).collect(), ..red.clone() })
}

/// Runs named tests of one package's test binary; each must have run and passed, so a renamed, ignored or removed
/// test is red.
const RED_TESTS: &str = "red_tests() { local p=$1 of=$2 out n; shift 2; out=$(mktemp)
  (cd rust && cargo test --locked -p \"$p\" $of -- --test-threads=1 --exact \"$@\") 2>&1 | tee \"$out\"
  [ \"${PIPESTATUS[0]}\" = 0 ] || { rm -f \"$out\"; return 1; }
  n=$(grep -Eo 'test result: ok\\. [0-9]+ passed; 0 failed' \"$out\" | tail -n 1 | tr -dc '0-9 ' | awk '{print $1}'); rm -f \"$out\"
  [ \"$n\" = $# ] || { echo \"$# red tests were asked and ${n:-none} passed: $*\"; return 1; }; }
";

/// The red on the tree the engine judged: the change merged onto main, which is not the lane's tip. The engine's
/// own commit of that merge stands for the tip in every read and every proof, so the model sees the lines the
/// failure names and a proof reruns what was red. It is in the engine's store alone, so it is brought here first,
/// under no name. None when there is none, or it does not come: the tip answers then.
fn as_judged(red: &LandRed, repo: &Path, stores: &[PathBuf]) -> Option<LandRed> {
    let judged = Some(&red.judged).filter(|j| j.len() == 40 && j.chars().all(|c| c.is_ascii_hexdigit()))?;
    brought(repo, judged, stores).then(|| LandRed { tip: judged.clone(), ..red.clone() })
}

/// Whether `repo` has this commit, from one of the engine's stores if it had not.
pub(crate) fn brought(repo: &Path, commit: &str, stores: &[PathBuf]) -> bool {
    let here = || git(repo, &["cat-file", "-e", &format!("{commit}^{{commit}}")], &[]).is_ok();
    let bring = |store: &PathBuf| {
        let from = store.display().to_string();
        git(repo, &["-c", "maintenance.auto=false", "-c", "gc.auto=0", "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &from, commit], &[]).is_ok() && here()
    };
    here() || stores.iter().any(bring)
}

/// Prints what cargo changes in Cargo.lock for the manifests as they are: offline, and nothing else moves.
const LOCK: &str = "was=$(mktemp) && cp rust/Cargo.lock \"$was\" && (cd rust && cargo metadata --offline --format-version 1 >/dev/null) || exit 1
echo '== Cargo.lock =='
diff -u --label a/rust/Cargo.lock --label b/rust/Cargo.lock \"$was\" rust/Cargo.lock
echo '== end ==' ";

/// A patch with what its Cargo.toml changes ask of Cargo.lock, written by cargo itself: the proof runs --locked, as the
/// landing engine does, and the author gets the whole change.
fn with_lock(patch: String, files: &Path, run: impl Fn(&Path, String, &[String]) -> Result<String, String>, canonical: impl Fn(&str) -> Result<String, String>) -> Result<String, String> {
    let touches = |name: &str| patch.lines().any(|l| l.starts_with("diff --git a/rust/") && l.ends_with(name));
    if !touches("/Cargo.toml") || touches("/Cargo.lock") {
        return Ok(patch);
    }
    let bare = files.join("no-lock.diff");
    crate::atomic_write(&bare, patch.as_bytes(), true).map_err(|e| e.to_string())?;
    let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
    let log = run(&bare, format!("lock-{}", &sha[..12]), &["bash".into(), "-c".into(), LOCK.into()])?;
    let lines: Vec<&str> = log.lines().skip_while(|l| *l != "== Cargo.lock ==").skip(1).take_while(|l| *l != "== end ==").collect();
    if lines.is_empty() {
        return Ok(patch);
    }
    canonical(&format!("{patch}diff --git a/rust/Cargo.lock b/rust/Cargo.lock\n{}\n", lines.join("\n")))
}

/// Cure one red, recording each stage on the trajectory `id`: context, step, the looks it asks for and a step
/// after each, checks, proof. fire.cure_red is read before each model request and before the proofs; a cure held there goes on from that step.
pub fn cure(red: &LandRed, id: &str, env: &CureEnv<'_>) -> Verdict {
    let home = env.home;
    // What is left of the time the author was promised, but for `keep` of it. The first call is the promise.
    let promised = std::cell::OnceCell::new();
    let left = |keep: u64| promised.get_or_init(|| (env.begin)()).saturating_sub(keep).saturating_sub(crate::now_secs());
    let repo = PathBuf::from(env.repo.trim());
    if env.repo.trim().is_empty() || !repo.is_dir() {
        return Verdict::Unready(format!("fire.repo names no checkout ({:?}), so the lane's tip cannot be read", env.repo));
    }
    let bridge = match &env.bridge {
        Ok(b) => b.clone(),
        Err(why) => return Verdict::Unready(why.clone()),
    };
    let door = match &env.door {
        Ok(door) => door,
        Err(why) => return Verdict::Unready(format!("fire.cure_model names no model to ask: {why}")),
    };
    if git(&repo, &["cat-file", "-e", &format!("{}^{{commit}}", red.tip)], &[]).is_err() {
        return Verdict::No(format!("the tip {} is not in {}, so nothing can be read or proven on it", red.tip, repo.display()));
    }
    let job = env.fab.job(&red.job).unwrap_or_default();
    let argv: Vec<String> = job
        .get("argv")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // The reds alone, else the failing job's own command, on that tree alone and on it plus the patch.
    let narrow = reds_alone(red);
    let small = narrow.is_some();
    let what = if small { "the reds' own rerun" } else { "the failing job's own command" };
    let argv = narrow.unwrap_or(argv);
    if argv.is_empty() {
        return Verdict::No(format!("{} has no command that runs it alone, and Fab keeps no command for the failing job {:?}, so no patch can be proven", red.ids.join(", "), red.job));
    }
    // Twice red at this very tip is the tip's own red; else a change was judged on the tree it makes with main.
    let judged = if red.there { None } else { as_judged(red, &repo, &env.stores) };
    let place = if judged.is_some() { "the tree the engine judged" } else { "the lane's tip" };
    let red = judged.as_ref().unwrap_or(red);
    let log = env.fab.log(&red.job);
    let ctx = build_context(red, &repo, log.as_deref());
    let files = home.traj_dir(id).join("files");
    let _ = crate::ensure_dir_0700(&files);
    let _ = crate::atomic_write(&files.join("context.txt"), ctx.prompt.as_bytes(), true);
    note(home, id, "context", json!({"chars": ctx.prompt.len() + SYSTEM.len(), "files": ctx.files, "log_read": ctx.log_read, "merge_base": ctx.merge_base, "at": red.tip, "words": WORDS}));

    let hold = |at: &str, prompt: &str, (round, effort): (usize, usize), no: Option<&str>| {
        if (env.on)() {
            return None;
        }
        let _ = crate::atomic_write(&files.join("held.txt"), prompt.as_bytes(), true);
        note(home, id, HELD, json!({"at": at, "no": no, "round": round, "effort": effort}));
        Some(Verdict::Held)
    };
    let kept = |name: &str| fleetd_infra::fs::read_regular(&files.join(name)).ok().and_then(|b| String::from_utf8(b).ok());
    // Where this cure was held, when no request went out since: its answers are paid for and are not asked again.
    let resume = home.log_ledger(id).verify_and_read().ok()
        .and_then(|events| events.into_iter().rev().find(|e| e.kind == HELD || e.kind == REQUEST))
        .filter(|e| e.kind == HELD)
        .map(|e| e.payload);

    let mut prompt = ctx.prompt.clone();
    // What the model said when it last asked for a look, and every look it had: the same look again shows nothing new.
    let mut first: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut round = 1;
    // Many places of one cause are more to write than to think: at "low" three answers of nine went whole to thinking,
    // 60 to 130 s each, and the proof of a right patch ran out of time; at "none" it was right in 59 s.
    let mut effort = usize::from(ctx.many);
    let mut refused = false;
    let of_main = red.lane.starts_with(crate::resident::MAIN);
    // The form asked for: a diff, or edits once a diff did not apply.
    let mut by_edits = false;
    let mut longest = if ctx.many { LONG_ANSWER_TOKENS } else { MAX_ANSWER_TOKENS };
    let mut last = false;
    let mut looked = 0;
    let mut given = false;
    if let Some((asked, at)) = kept("held.txt").zip(resume) {
        prompt = asked;
        (round, effort) = (at["round"].as_u64().unwrap_or(1) as usize, at["effort"].as_u64().unwrap_or(0) as usize);
        first = at["no"].as_str().map(str::to_owned);
    }
    // Off or a restart cut this cure after its answer: the patch is in hand, and Fab's keys name the same proofs.
    let (patch, reason) = if let Some(patch) = kept("patch.diff") { (patch, kept("reason.txt").unwrap_or_default()) } else { loop {
        if let Some(stopped) = hold(if first.is_some() { "look" } else { REQUEST }, &prompt, (round, effort), first.as_deref()) {
            return stopped;
        }
        // A look that cannot be answered leaves the last no standing, never a box's fault in its place.
        let kept = |why: String, first: &Option<String>| first.as_ref().map(|no| Verdict::No(format!("the model says no: {no} (no further look: {why})")));
        let most = match admit(home, id, &env.cfg, &door.model, &prompt, (round > 1, longest)) {
            Ok(most) => most,
            Err(refused) => {
                let (Verdict::No(why) | Verdict::Unready(why)) = &refused else { return refused };
                return kept(why.clone(), &first).unwrap_or(refused);
            }
        };
        let within = left(if last || refused { PROOF_S } else { PROOF_S + LAST_S });
        // With no more time than that it answers from what it thought before.
        let effort_now = if last && left(PROOF_S) < LAST_S + LOOK_S { EFFORTS.len() - 1 } else { effort };
        if left(PROOF_S) < 10 {
            let why = first.unwrap_or_else(|| "a restart cut it".into());
            return Verdict::No(format!("no patch in the time this cure has. Its last word: {why}"));
        }
        let answered = match step(&bridge, door, (&system(last, by_edits, of_main), &prompt), (most, within.max(10)), EFFORTS[effort_now], id) {
            Ok(a) => a,
            Err(why) => {
                note(home, id, "step", json!({"failure": why}));
                // A look's request ran into the time of the last ask: that one is made now.
                if !(last || refused) && (LOOK_S..=LAST_S).contains(&left(PROOF_S)) {
                    last = true;
                    round += 1;
                    prompt.push_str(NO_LOOK);
                    first = first.or(Some("it had no answer yet".into()));
                    continue;
                }
                if left(PROOF_S) < 10 {
                    return Verdict::No(format!("the model had no answer in the time this cure has. Its last word: {}", first.as_deref().unwrap_or("none")));
                }
                return kept(why.clone(), &first).unwrap_or_else(|| Verdict::Unready(format!("the model step failed: {why}")));
            }
        };
        let text = answered.get("answer").and_then(Value::as_str).unwrap_or_default().to_owned();
        let named = |what: &str| if round == 1 { format!("{what}.txt") } else { format!("{what}-{round}.txt") };
        let _ = crate::atomic_write(&files.join(named("answer")), text.as_bytes(), true);
        // `model` is the endpoint's own word for what answered (null when it named none), `asked` what the request named.
        note(home, id, "step", json!({
            "model": answered.get("model"), "asked": door.model, "prompt_tokens": answered.get("prompt_tokens"),
            "completion_tokens": answered.get("completion_tokens"), "ms": answered.get("ms"), "finish": answered.get("finish"),
            "effort": EFFORTS[effort_now],
        }));
        // The whole answer went to thinking (4 of the first 13 replays): it answers at the next effort, from where it had got to.
        if effort_now + 1 < EFFORTS.len() && text.trim().is_empty() && answered.get("finish").and_then(Value::as_str) == Some("length") {
            let thought = answered.get("thought").and_then(Value::as_str).unwrap_or_default();
            prompt.push_str(&format!("\n\nYou ran out of room while thinking. The end of your thinking was:\n{thought}\nAnswer now in one of the three forms."));
            effort += 1;
            round += 1;
            first = Some("its whole answer went to thinking".into());
            continue;
        }
        // Half a patch is none, whatever it reads as.
        if !refused && !text.trim().is_empty() && text.matches(FENCE).count() < 2 && left(PROOF_S) >= LAST_S && answered.get("finish").and_then(Value::as_str) == Some("length") {
            refused = true;
            longest = LONG_ANSWER_TOKENS;
            round += 1;
            prompt.push_str("\n\nYour last answer was cut off: it was longer than an answer may be. Give the whole diff again, one line of context above and below each change, and one line saying why.");
            first = Some("its answer was longer than one may be".into());
            continue;
        }
        let (answer, unfit) = match of_edits(&repo, &red.tip, &text, &files) {
            Some(Ok(p)) => (Answer::Patch(p), None),
            Some(Err(why)) => (Answer::Patch(String::new()), Some(why)),
            None => (parse_answer(&text), None),
        };
        match answer {
            Answer::Patch(p) => {
                let reason = prose(&text);
                if let Some(why) = weakens_a_test(&p) {
                    let why = format!("the model's patch is refused: {why}. {reason}");
                    if refused || left(PROOF_S) < LAST_S {
                        return Verdict::No(why);
                    }
                    refused = true;
                    prompt.push_str(&format!("\n\nYour last answer was:\n{text}\n{why}\nCure it without that. An assertion's line stays as it is. If it has to change, answer NO: and say what it should be."));
                    round += 1;
                    first = Some(why);
                    continue;
                }
                let whole = unfit.map_or_else(|| canonical_patch(&repo, &red.tip, &p, &files), Err);
                match whole.and_then(|p| broken_json(&repo, &red.tip, &p, &files).map_or(Ok(p), Err)) {
                    Ok(p) => break (p, reason),
                    // Git's own words go back to the model once more, while there is time for an answer, with the lines it meant.
                    Err(why) => {
                        let why = format!("{why}. {reason}");
                        if refused || left(PROOF_S) < LAST_S {
                            return Verdict::No(why);
                        }
                        refused = true;
                        let there = crate::cure_edits::true_lines(&p, &|path| text_at(&repo, &red.tip, path));
                        let ask = crate::cure_edits::ASK;
                        prompt.push_str(&format!("\n\nYour last answer was:\n{text}\nIt was not proven: {why}\nThe tip has these lines there (the number before each is no part of it):\n{there}{ask}"));
                        by_edits = true;
                        round += 1;
                        first = Some(why);
                    }
                }
            }
            Answer::No(why, need) => {
                let fresh: Vec<&String> = need.iter().filter(|n| !seen.contains(n)).take(4).collect();
                // The files the last ask still names are given, once, while there is time to read them.
                let give = last && !given && !fresh.is_empty() && left(PROOF_S) >= LAST_S + LOOK_S;
                given |= give;
                if !give && (last || fresh.is_empty() || left(PROOF_S) < LAST_S + LOOK_S) {
                    // Asking for a look is no answer to an author: with no look left it says what it has, once.
                    if need.is_empty() || last || left(PROOF_S) < LOOK_S {
                        return Verdict::No(format!("the model says no: {why}"));
                    }
                    last = true;
                    round += 1;
                    prompt.push_str(NO_LOOK);
                    first = Some(why);
                    continue;
                }
                let shown = looks(&repo, &red.tip, &ctx, &fresh);
                looked += 1;
                last |= looked >= LOOKS;
                prompt.push_str(&format!("\n\nYou asked to look at {}. At the tip:\n{shown}", fresh.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(", ")));
                if give {
                    prompt.push_str(NO_LOOK);
                } else if last {
                    // What nearly every cure needs, asked for or not: where the red is, and what the change did.
                    let own = looks(&repo, &red.tip, &ctx, &ctx.places.iter().collect::<Vec<_>>());
                    let did = lane_diff(&repo, &ctx.merge_base, &red.tip, &ctx.near, LOOK_CHARS);
                    prompt.push_str(&format!("The places the reds name:\n{own}The change, nearest the red first:\n{did}{NO_LOOK}"));
                } else {
                    prompt.push_str("Answer with the diff, another need_files: line, or NO: and the reason.");
                }
                round += 1;
                let _ = crate::atomic_write(&files.join(format!("context-{round}.txt")), prompt.as_bytes(), true);
                note(home, id, "look", json!({"asked": fresh, "chars": prompt.len() + SYSTEM.len()}));
                seen.extend(fresh.into_iter().cloned());
                first = Some(why);
            }
            Answer::Neither(said) => {
                let why = format!("the model answered neither a patch nor a no: {said}");
                if refused || left(PROOF_S) < LAST_S {
                    return Verdict::No(why);
                }
                refused = true;
                round += 1;
                let how = if text.contains("@@ ") {
                    "It names no file. Give the same diff in one fenced block, its first lines --- a/PATH and +++ b/PATH with the file's path from the repository's root, then the hunks."
                } else {
                    "Answer in one of them."
                };
                prompt.push_str(&format!("\n\nYour last answer was in none of the three forms:\n{}\n{how}", cap(&text, 4000)));
                first = Some(why);
            }
        }
    } };
    if let Some(why) = weakens_a_test(&patch) {
        return Verdict::No(format!("the model's patch is refused: {why}"));
    }
    // A written patch is worth more time than its answer had.
    let wait = || Duration::from_secs(promised.get_or_init(|| (env.begin)()).saturating_add(LATE_S - 5).saturating_sub(crate::now_secs()));
    let prove = |ask: &ProofAsk<'_>| or_late(left(0), env.late, || env.fab.prove(ask));
    let patch = match with_lock(patch, &files, |patch, key, argv| {
        let lock_wait = Duration::from_secs(left(5));
        if lock_wait.is_zero() {
            return Err("its cure's time is over before cargo could update Cargo.lock".into());
        }
        let ask = ProofAsk { repo: &repo, tip: &red.tip, patch: Some(patch), key: format!("fire-{id}-{key}"), argv, since: red.at, small: true, fast: "", wait: lock_wait };
        let ran = env.fab.prove(&ask);
        note(home, id, "lock", json!({"job": ran.job, "exit": ran.exit, "said": ran.said}));
        let log = env.fab.log(&ran.job).unwrap_or_default();
        if ran.exit == Some(0) { Ok(log) } else { Err(format!("Fab job {}: {}", ran.job, failures(&log, &[]).first().map_or(ran.said, |f| f.text.clone()))) }
    }, |patch| canonical_patch(&repo, &red.tip, patch, &files)) {
        Ok(patch) => patch,
        Err(why) => return Verdict::No(format!("the patch changes a Cargo.toml and cargo wrote no Cargo.lock for it: {why}. {reason}")),
    };
    let patch_file = files.join("patch.diff");
    let _ = crate::atomic_write(&files.join("reason.txt"), reason.as_bytes(), true);
    if let Err(e) = crate::atomic_write(&patch_file, patch.as_bytes(), true) {
        return Verdict::Unready(format!("the patch did not write: {e}"));
    }
    if let Some(stopped) = hold("proof", &prompt, (round, effort), None) {
        return stopped;
    }
    if (env.over)() {
        return Verdict::No(TOO_LATE.into());
    }
    // The patch on the tip, then on main as it is now: that is what its author lands.
    let on_tip = match patched(&repo, &red.tip, &patch_file, &files).and_then(|tree| made(&repo, &tree, &red.tip)) {
        Ok(commit) => commit,
        Err(why) => return Verdict::Unready(format!("the patch made no commit: {why}")),
    };
    let (stands, on) = match on_main(red, judged.is_some(), (&repo, &on_tip), (env.main)(), OsStr::new("git")) {
        Ok(Some(there)) => there,
        Ok(None) => (on_tip, String::new()),
        Err(why) => return Verdict::No(format!("main moved: {why}. The patch fits the tip it was made on and is UNPROVEN: {}. {reason}", patch_file.display())),
    };
    let with = if on.is_empty() { "the tip plus the patch".to_owned() } else { format!("{on} with your change and the patch") };
    let types = judged.is_some() && !red.ids.is_empty() && red.ids.iter().all(|i| i.starts_with("types:"));
    let says = |it: fn(&str) -> bool| log.as_deref().is_some_and(|l| l.lines().any(it));
    let sure = types && says(short_error);
    let beyond = types && !sure && says(|l| l.trim_start().starts_with("Finished `"));
    let argv = log.as_deref().filter(|_| sure).and_then(|log| compiled_alone(red, log, &patch)).unwrap_or_else(|| argv.clone());
    // What the change itself is for: its own tests run beside the reds, and a patch that takes that back turns them.
    let own = if small && !types { crate::cure_beside::own_tests(&repo, red, &patch) } else { Vec::new() };
    let with_own = |ids: Vec<String>| reds_alone(&LandRed { ids, ..red.clone() }).filter(|_| !own.is_empty());
    let argv_cured = with_own([&red.ids[..], &own].concat()).unwrap_or_else(|| argv.clone());
    let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
    // A key names one payload for ever, so it holds what is run: a cure begun again by a newer release asks another thing.
    let asked = fleetd_infra::crypto::sha256_hex(format!("{}\n{}", red.tip, argv_cured.join("\n")).as_bytes());
    let key = |what: &str| format!("fire-{id}-{what}-{}", &asked[..8]);
    let room = |commit: &str| {
        let asked = crate::now_secs();
        let said = in_a_room(red, &repo, commit, env, left(5));
        note(home, id, "room", json!({"s": crate::now_secs().saturating_sub(asked), "patched": commit != red.tip, "said": said.as_ref().map_or_else(Clone::clone, |p| p.said.clone())}));
        said
    };
    let roomed = ((sure || beyond) && env.rooms && !wait().is_zero()).then(|| room(&stands));
    // Green there with the patch says something only if the same is red there without it.
    let alone_there = roomed.as_ref().filter(|r| beyond && r.as_ref().is_ok_and(|r| r.exit == Some(0))).map(|_| room(&red.tip));
    let unproven = |why: Option<&String>| Proved { said: format!("what failed is not Rust, so only the landing engine can run it again: {}", why.map_or("it is not asked here", String::as_str)), ..Proved::default() };
    let missed = beyond.then(|| unproven(roomed.as_ref().and_then(|r| r.as_ref().err())));
    let roomed = roomed.and_then(Result::ok).or(missed);
    let proof_wait = wait();
    let alone = ProofAsk { repo: &repo, tip: &red.tip, patch: None, key: key("red"), argv: &argv, since: red.at, small, fast: &env.fast, wait: proof_wait };
    // With main known the commit holds the patch, and is in the proof's name; else Fab lays the patch on the tip.
    let named = if on.is_empty() { &sha[..12] } else { &stands[..12] };
    let cured = ProofAsk { repo: &repo, tip: if on.is_empty() { &red.tip } else { &stands }, patch: on.is_empty().then_some(patch_file.as_path()), key: key(&format!("cure-{named}")), argv: &argv_cured, since: red.at, small, fast: &env.fast, wait: proof_wait };
    let (red_run, mut cure_run) = if roomed.is_none() && proof_wait.is_zero() {
        let expired = || Proved { said: "its cure's time is over before the proof started".into(), ..Proved::default() };
        (expired(), expired())
    } else {
        or_late(left(0), env.late, || std::thread::scope(|s| {
            let a = s.spawn(|| fleetd_infra::dutyio::fold("fire-cure-prove-alone", || match (red.there, sure || beyond) {
                (true, _) => Proved { job: red.job.clone(), exit: Some(1), said: "the landing engine's own runs of this head".into(), ended_unsure: false },
                _ if alone_there.is_some() => alone_there.clone().map(|r| r.unwrap_or_else(|why| unproven(Some(&why)))).unwrap_or_default(),
                (_, true) => Proved { job: red.job.clone(), exit: Some(1), said: "the engine's own run of this tree".into(), ended_unsure: false },
                _ => env.fab.prove(&alone),
            }));
            let b = s.spawn(|| fleetd_infra::dutyio::fold("fire-cure-prove-cured", || roomed.clone().unwrap_or_else(|| env.fab.prove(&cured))));
            (a.join().unwrap_or_default(), b.join().unwrap_or_default())
        }))
    };
    // Only tests of the change are red with the patch: it is the patch's doing where they are green without it.
    let (mut lost, mut all): (Vec<String>, String) = Default::default();
    if !own.is_empty() && cure_run.exit.is_some_and(|c| c != 0) {
        let log = env.fab.log(&cure_run.job).unwrap_or_default(); // fail-open-allow: with no red named the run stands as it is, red
        let red_now = crate::cure_beside::failed_in(&log);
        let of = |ids: &[String]| ids.iter().filter(|id| red_now.contains(crate::cure_beside::name_of(id))).cloned().collect::<Vec<_>>();
        lost = if of(&red.ids).is_empty() { of(&own) } else { Vec::new() };
        if let Some(theirs) = with_own(lost.clone()).filter(|_| !lost.is_empty() && !wait().is_zero()) {
            let tells = |run: &Proved| run.exit.is_some();
            let before = prove(&ProofAsk { repo: &repo, tip: &red.tip, patch: None, key: key(&format!("own-{}", &fleetd_infra::crypto::sha256_hex(theirs.join("\n").as_bytes())[..8])), argv: &theirs, since: red.at, small, fast: &env.fast, wait: wait() });
            let log = env.fab.log(&before.job).unwrap_or_default(); // fail-open-allow: as above
            let had = crate::cure_beside::failed_in(&log);
            lost.retain(|id| tells(&before) && !had.contains(crate::cure_beside::name_of(id)));
            // All of it was red before: then the reds are asked alone, and that run's own exit is the answer. That a red is not
            // among the failed names says nothing: its crate may not compile with the patch, or the run ended before its list.
            if lost.is_empty() && tells(&before) && !wait().is_zero() {
                all = std::mem::take(&mut cure_run.job);
                cure_run = prove(&ProofAsk { argv: &argv, key: key(&format!("reds-{named}")), wait: wait(), ..cured });
            }
        } else {
            lost.clear();
        }
    }
    note(home, id, "proof", json!({
        "beside": own, "lost": lost, "all": all,
        "on": on,
        "tip_alone": {"job": red_run.job, "exit": red_run.exit, "said": red_run.said},
        "with_patch": {"job": cure_run.job, "exit": cure_run.exit, "said": cure_run.said},
    }));
    let green = red_run.exit.is_some_and(|c| c != 0) && cure_run.exit == Some(0);
    match (red_run.exit, cure_run.exit) {
        (Some(0), _) => Verdict::No(format!(
            "the red does not reproduce: {what} exits 0 on {place} alone ({}), so it is {}; re-cut onto main and queue again",
            run_name(&red_run.job),
            if judged.is_some() { "a flake or the node's" } else { "the merge's red or a flake" }
        )),
        (_, None) => Verdict::No(format!(
            "a patch was written, but its proof gave no verdict in the time this cure has ({}: {}), so it is UNPROVEN: {}{}. {reason}",
            run_name(&cure_run.job), cure_run.said, patch_file.display(),
            // The note carries its own leading space and no trailing period: the format's ". " supplies that. `on` is
            // "main at <sha>", so the bare sha is handed to the note, which names main once.
            if on.is_empty() || !cure_run.ended_unsure { String::new() } else { format!(" {}", main_run_note(on.strip_prefix("main at ").unwrap_or(&on))) }
        )),
        (None, _) => Verdict::No(format!("the tip-alone run gave no verdict ({}: {})", run_name(&red_run.job), red_run.said)),
        _ if green => Verdict::Patch {
            patch,
            job: cure_run.job,
            red_job: red_run.job,
            on,
        },
        (_, Some(_)) if !lost.is_empty() => Verdict::No(format!(
            "the model's patch takes back what the change behind it is for: {} went red on {with} ({}), and is green without the patch. {reason}",
            lost.join(", "), run_name(&cure_run.job)
        )),
        (_, Some(exit)) => Verdict::No(format!(
            "the model's patch did not turn the red green: {what} exits {exit} on {with} ({}; the tip alone was red in {}).{} {reason}",
            run_name(&cure_run.job),
            run_name(&red_run.job),
            if on.is_empty() { String::new() } else { " Something main has now may be what is red there: the patch was not run on your tip alone.".to_owned() }
        )),
    }
}

pub fn main_run_note(sha: &str) -> String {
    format!("main ({sha}): not known, the run there timed out")
}

/// The red a row to its author is about: its lane, its tip and what was red.
fn for_red(red: &LandRed) -> String {
    let tip: String = red.tip.chars().take(12).collect();
    let reds = red.ids.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
    if crate::resident::early(red) {
        return format!("a red of main at {tip} ({reds})");
    }
    format!("your red on {} at {tip} ({reds})", red.lane)
}

/// The first word to a red's author, before the model is asked. It holds nobody: the author's own cure comes in as ever.
pub(crate) fn begun_text(red: &LandRed, by: u64) -> String {
    format!("[FYI] cure-a-red: a cure is being tried for {}. Its answer, a patch or a no, comes by {}. Do other work until then; if you see the cure yourself, make it now, nothing waits for this one.", for_red(red), clock_of(by))
}

/// The word to its author at the time his answer was due, where the patch is written and its proof still runs.
pub(crate) fn late_text(red: &LandRed, patch_path: &Path, by: u64) -> String {
    format!("[FYI] cure-a-red: a patch for {} is written, and its proof still runs: {}. It is UNPROVEN until you hear its end, by {} at the latest. If you have your own cure by now, enter that.", for_red(red), patch_path.display(), clock_of(by))
}

/// A time as its reader's clock shows it.
pub(crate) fn clock_of(by: u64) -> String {
    let by = i64::try_from(by).unwrap_or_default();
    fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").map_or_else(|_| format!("{} UTC", fleetd_infra::time::Zone::utc().clock_12h(by)), |z| format!("{} PT", z.clock_12h(by)))
}

/// How a patch comes in. The engine brings a change that went out back whole when its own branch is entered again; a new lane
/// from main, or main merged first, brings only what is new, and no test says that the rest is missing.
fn way_in(red: &LandRed, patch_path: &Path) -> String {
    let apply = format!("git apply {}", patch_path.display());
    if crate::resident::early(red) {
        return format!("no change is named for this red yet; the author of the one that will be hears it then. To mend main now: a new lane from main, {apply}, commit, fleet land enter.");
    }
    match red.lane.strip_prefix(crate::resident::OUT) {
        // Of several landings from one branch the later ones are named with ~2, ~3.
        Some(change) => format!(
            "your whole change went out of main for this red.\nBranch: {}\nCommit this patch there ({apply}); do not start a new lane, do not merge main.\nThen fleet land enter there: it brings your whole change back.",
            change.split('~').next().unwrap_or(change)
        ),
        None => format!("merge main, apply it on your lane ({apply}) and queue again."),
    }
}

/// The one row the author is told: the proven patch with both jobs, which rings, or the plain no, which does not. An unready
/// box tells nobody.
pub fn verdict_text(red: &LandRed, verdict: &Verdict, patch_path: &Path) -> Option<String> {
    let about = for_red(red);
    let in_room = matches!(verdict, Verdict::Patch { job, .. } if job.starts_with('/'));
    let on = match verdict {
        Verdict::Patch { on, .. } if !on.is_empty() && crate::resident::early(red) => format!("{on} with this patch"),
        Verdict::Patch { on, .. } if !on.is_empty() => format!("{on} with your change and this patch"),
        _ => "the tip plus this patch".to_owned(),
    };
    let proven = if in_room && crate::resident::early(red) {
        "main as it is now with this patch passes the check that every change has on its way in".to_owned()
    } else if in_room {
        "your change with this patch, on main as it is now, passes the check that every change has on its way in".to_owned()
    } else if !red.ids.is_empty() && red.ids.iter().all(|i| i.starts_with("types:")) {
        format!("on {on} what did not compile does so with all its tests, and so do the parts this patch touches; the others the door asks as you enter")
    } else {
        format!("the reds' own rerun, or the failing job's own command: your reds are gone on {on}")
    };
    match verdict {
        // [ACT], and the patch's place first: a service's [FYI] row rings no seat, and a ring shows the first words alone.
        Verdict::Patch { patch, job, red_job, .. } => Some(format!(
            "[ACT] @{} cure-a-red: git apply {} cures {about}: a patch proven by {} ({proven}; the tip alone was red in {red_job}). It lands nothing: {}\n{FENCE}diff\n{}{FENCE}",
            red.seat, patch_path.display(),
            run_name(job),
            way_in(red, patch_path),
            cap(patch, 6000)
        )),
        Verdict::No(why) => Some(format!("[FYI] cure-a-red: no patch for {about}: {why}")),
        Verdict::Unready(_) | Verdict::Held => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_that_does_not_compile_is_proven_by_it_and_by_what_the_patch_touches() {
        let ids = ["console", "front", "hooks", "tasks"].map(|p| format!("types:rust/crates/fleetd-{p}")).to_vec();
        let red = LandRed { lane: "lane/x".into(), tip: "t".into(), ids, ..Default::default() };
        let log = "crates/fleetd-console/src/a.rs:274:22: error[E0063]: missing field\nerror: could not compile `fleetd-console` (lib) due to 1 previous error\nerror: could not compile `fleetd-console` (lib test) due to 1 previous error\n";
        let asked = |log: &str, paths: &[&str]| compiled_alone(&red, log, &paths.iter().map(|p| format!("diff --git a/{p} b/{p}\n")).collect::<String>()).map(|a| a[2].clone());
        assert!(asked(log, &["rust/crates/fleetd-console/src/a.rs"]).unwrap().contains("cargo check --locked --all-targets -p fleetd-console )"));
        assert!(asked(log, &["rust/crates/fleetd-tasks/src/union.rs"]).unwrap().contains("--all-targets -p fleetd-console -p fleetd-tasks )"), "what the patch changes compiles too");
        assert_eq!(asked(log, &["rust/crates/fleetd-console/src/a.rs", "rust/Cargo.lock"]), None, "a manifest reaches every part");
        assert_eq!(asked("crates/fleetd-console/src/a.rs:1:1: error: no", &["rust/crates/fleetd-console/src/a.rs"]), None, "no part is named: all of them");
    }

    #[test]
    fn failure_lines_keep_the_fail_block_and_drop_the_passes() {
        let log = "PASS a\nPASS b\nFAIL leak: 1 finding(s)\n  HOST_PATH x.rs:3: a host path\n".to_owned() + &"PASS z\n".repeat(40);
        let got = shown(&failures(&log, &[]), &log);
        assert!(got.contains("FAIL leak") && got.contains("HOST_PATH x.rs:3"), "{got}");
        assert!(got.matches("PASS z").count() < 15, "the passes past the block are dropped: {got}");
    }

    #[test]
    fn all_remove_and_strays_handle_new_files_empty_patches_and_huge_lines() {
        assert!(!all_remove(""), "empty patch has no hunks");
        assert!(!all_remove("diff --git a/a b/a\nold mode 100644\nnew mode 100755\n"), "mode-only patch has no hunks");
        // Add-only hunk in file 1 followed by a quoted-path file 2 that removes a line:
        // file 2's `--- "a/..."` header must NOT count as a removed line of file 1's hunk.
        let add_then_quoted = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,3 @@\n line1\n+added\n line2\ndiff --git \"a/src/b c.rs\" \"b/src/b c.rs\"\n--- \"a/src/b c.rs\"\n+++ \"b/src/b c.rs\"\n@@ -1,2 +1,2 @@\n-old\n+new\n keep\n";
        assert!(!all_remove(add_then_quoted), "add-only hunk before quoted file header must not satisfy all_remove");
        // Removing a literal `-- comment` line inside a hunk produces `--- comment`, which IS a real removal.
        let removes_dash_comment = "diff --git a/src/a.sql b/src/a.sql\n--- a/src/a.sql\n+++ b/src/a.sql\n@@ -1,2 +1,1 @@\n--- old comment\n SELECT 1;\n";
        assert!(all_remove(removes_dash_comment), "removing a `-- comment` line is a real removal");

        // Multi-file patch: edited file at line 200 + new file (`--- /dev/null`).
        // The new file's `@@ -0,0` hunk must NOT be attributed to the previous file `src/a.rs`.
        let asked_edit_then_new = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -200,3 +200,3 @@\n x\n-y\n+z\ndiff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\n";
        let out_strayed = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -10,3 +10,3 @@\n x\n-y\n+z\ndiff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\n";
        assert_eq!(
            strays(asked_edit_then_new, out_strayed),
            Some(("src/a.rs".to_owned(), 10)),
            "a new file after src/a.rs must not mask a strayed hunk in src/a.rs"
        );

        // Opposite order: model emits new file before src/a.rs, git diff sorts src/a.rs before src/new.rs.
        let asked_new_then_edit = "diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\ndiff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -200,3 +200,3 @@\n x\n-y\n+z\n";
        assert_eq!(
            strays(asked_new_then_edit, asked_edit_then_new),
            None,
            "a valid multi-file patch with new file before edited file must not be falsely flagged as stray"
        );

        // Huge line number in asked diff must not overflow/panic.
        let huge = format!("--- a/src/a.rs\n+++ b/src/a.rs\n@@ -{},1 +1,1 @@\n-x\n+y\n", usize::MAX);
        let normal = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,1 @@\n-x\n+y\n";
        assert_eq!(strays(&huge, normal), Some(("src/a.rs".to_owned(), 1)));

        // A hunk with no numbers names no line, so it allows none.
        let far_and_bare = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -200,1 +200,1 @@\n-x\n+y\n@@ @@\n-q\n+r\n";
        assert_eq!(strays(far_and_bare, normal), Some(("src/a.rs".to_owned(), 1)));
    }

    /// A red main itself has: its change is in, and only the patch has to fit what main is now.
    #[test]
    fn a_patch_main_no_longer_takes_is_said_and_one_it_takes_stands_on_it() {
        let dir = std::env::temp_dir().join(format!("fire_cure_on_main_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"], &[]).unwrap();
        let commit = |file: &str, body: &str, from: &str| {
            if !from.is_empty() { git(&dir, &["checkout", "-q", "--detach", from], &[]).unwrap(); }
            std::fs::write(dir.join(file), body).unwrap();
            git(&dir, &["add", "-A"], &[]).unwrap();
            git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", body], &[]).unwrap();
            git(&dir, &["rev-parse", "HEAD"], &[]).unwrap().trim().to_owned()
        };
        let tip = commit("a.txt", "answer=41\n", "");
        let patch = commit("a.txt", "answer=42\n", &tip);
        let red = LandRed { lane: "main: broken by lane/x".into(), tip: tip.clone(), ids: vec!["t".into()], ..Default::default() };
        let on = |head: &str| on_main(&red, false, (&dir, &patch), Some((dir.clone(), head.to_owned())), OsStr::new("git"));
        let (stands, at) = on(&commit("b.txt", "beside\n", &tip)).unwrap().unwrap();
        assert!(["a.txt", "b.txt"].iter().all(|f| git(&dir, &["show", &format!("{stands}:{f}")], &[]).is_ok_and(|t| t == "answer=42\n" || t == "beside\n")) && at.starts_with("main at "));
        let why = on(&commit("a.txt", "answer=40\n", &tip)).unwrap_err();
        assert!(why.contains("no longer takes the patch") && why.contains("(a.txt)"), "{why}");
        assert_eq!(on(&"0".repeat(40)), Ok(None), "a main that is not here says nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn still_fits_on_a_git_that_refuses_the_merge_base_flag() {
        let dir = std::env::temp_dir().join(format!("fc_oldgit_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"], &[]).unwrap();
        let commit = |from: &str, file: &str, body: &str| {
            if !from.is_empty() { git(&repo, &["checkout", "-q", "--detach", from], &[]).unwrap(); }
            std::fs::write(repo.join(file), body).unwrap();
            git(&repo, &["add", "-A"], &[]).unwrap();
            git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c"], &[]).unwrap();
            git(&repo, &["rev-parse", "HEAD"], &[]).unwrap().trim().to_owned()
        };
        let base = commit("", "a.txt", "answer=41\n");
        let base = commit(&base, "b.txt", "keep\n");
        let tip = commit(&base, "a.txt", "answer=42\n");
        let head = commit(&base, "b.txt", "main\n");
        let stale = dir.join("stale.diff");
        std::fs::write(&stale, "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-keep\n+keep2\n").unwrap();
        let red = LandRed { lane: "lane/x".into(), tip, base, ..Default::default() };
        let fake = crate::oldgit::refusing(&dir, &["merge-base"]);
        assert!(!still_fits(&red, &repo, &stale, &dir, Some((repo.clone(), head)), fake.as_os_str()), "a stale patch does not fit on the old git");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
