//! A row says which versions may not go live: "BAD without CURE" keeps back a version that holds BAD and not CURE (the cure may
//! be named later), "needs CURE" every version without it. The follower takes the newest commit of main that fits every row
//! ([`release_follower`]: the pick, the pre-build, the look before the switch, and each look of the trial after it), and an ask by
//! name obeys them too. Whoever reads a change writes one with `fleet land read SHA --no --not-live WHY`. A row ends by
//! itself: with the live version past it, or at its end time, which its asker is told ahead and once more. A commit that main took out again needs no
//! row: its undo is its cure ([`release_follower`] `undone_in`).
//!
//! One file a row, `<estate>/not-without/`: the verb writes one and the follower removes one, so neither rewrites the other's.
//! `<estate>/not-without.jsonl` keeps what was said and how it ended.

use crate::release_follow_history as history;
use crate::release_follower::{carries_live, front_live_sha, git, newest_fit, on_trial, open_intents, owe_standing, read_main, short, standing_ended, tell_asker, undone_in, FollowState, Host, ReleaseFollowerSettings, LAND_RECORD, ROWS_KEY};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How long a row stands when nobody says, and the least and most it may be asked for.
pub const TTL_S: u64 = 6 * 3600;
pub const TTL_BOUNDS_S: std::ops::RangeInclusive<u64> = 600..=3 * 86_400;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// A version that holds it waits for the cure; None: every version does.
    pub bad: Option<String>,
    /// What lets a version go; None only beside `bad`, until somebody names it.
    pub cure: Option<String>,
    pub actor: String,
    pub reason: String,
    pub at: u64,
    pub until: u64,
}

impl Row {
    fn name(&self) -> &str { self.bad.as_deref().or(self.cure.as_deref()).unwrap_or_default() }
    fn words(&self) -> String {
        match (&self.bad, &self.cure) {
            (Some(bad), Some(cure)) => format!("{} without {}", short(bad), short(cure)),
            (Some(bad), None) => format!("{} without a cure", short(bad)),
            (None, cure) => format!("needs {}", short(cure.as_deref().unwrap_or_default())),
        }
    }
    fn why(&self) -> String { format!("the row \"{}\" of {} until {}: {}", self.words(), self.actor, clock(self.until), self.reason) }
}

fn clock(at: u64) -> String {
    let (zone, at) = (fleetd_infra::time::Zone::local(), i64::try_from(at).unwrap_or(i64::MAX));
    format!("{} {}", zone.clock_12h(at), zone.abbr_at(at))
}

const FOLDER: &str = "not-without";
fn folder(s: &ReleaseFollowerSettings) -> PathBuf { s.estate_root.join(FOLDER) }
fn place(s: &ReleaseFollowerSettings, row: &Row) -> PathBuf { folder(s).join(format!("{}{}.json", if row.bad.is_some() { "" } else { "needs-" }, row.name())) }

/// Every row that stands, the oldest first. One that does not read is an error: it may hold back anything.
pub fn standing(s: &ReleaseFollowerSettings) -> Result<Vec<Row>, String> { standing_in(&s.estate_root) }

/// [`standing`] in the follower's estate: what may not go live may not go out in public either ([`crate::source`]).
pub(crate) fn standing_in(estate: &Path) -> Result<Vec<Row>, String> {
    let dir = estate.join(FOLDER);
    let files = match std::fs::read_dir(&dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut rows: Vec<Row> = Vec::new();
    for file in files {
        let path = file.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if path.extension().is_none_or(|x| x != "json") { continue; }
        let raw = match fleetd_infra::fs::read_regular(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        rows.push(serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    rows.sort_by(|a, b| (a.at, a.name()).cmp(&(b.at, b.name())));
    Ok(rows)
}

/// Whether `sha` fits `row`: it lacks the bad commit, or main took that one out again before it, or it holds the
/// cure, which main did not take out again.
fn fits(row: &Row, host: &mut dyn Host, repo: &Path, sha: &str) -> Result<bool, String> {
    if let Some(bad) = &row.bad { if !stands_in(host, repo, bad, sha, true)? { return Ok(true); } }
    row.cure.as_deref().map_or(Ok(false), |cure| stands_in(host, repo, cure, sha, false))
}

/// Whether `sha` holds `commit` and no undo of it that stands. `unread` is the answer where an undo's own record does not read.
fn stands_in(host: &mut dyn Host, repo: &Path, commit: &str, sha: &str, unread: bool) -> Result<bool, String> {
    if !carries_live(host, repo, commit, sha)? { return Ok(false); }
    let Ok(undone) = undone_in(host, repo, commit, sha)? else { return Ok(unread) };
    Ok(!undone.iter().any(|u| !u.back && u.brought.iter().any(|c| c == commit)))
}

/// Why `sha` may not go live for the rows; None: it fits them all. What does not read keeps it back.
pub fn refuses(rows: &Result<Vec<Row>, String>, host: &mut dyn Host, repo: &Path, sha: &str) -> Option<String> {
    match rows {
        Err(e) => Some(format!("a row of what may not go live does not read ({e})")),
        Ok(rows) => rows.iter().find_map(|row| match fits(row, host, repo, sha) {
            Ok(true) => None,
            Ok(false) => Some(row.why()),
            Err(e) => Some(format!("{}, which did not read against it ({e})", row.why())),
        }),
    }
}

/// The row that ends the trial of `sha`: it surely does not fit it, and `from`, which would serve again, it does. A row that `from`
/// does not fit either is about what was live before, and one that does not read may be about anything: neither takes a version back.
pub(crate) fn ends_trial(s: &ReleaseFollowerSettings, host: &mut dyn Host, sha: &str, from: &str) -> Option<String> {
    standing(s).ok()?.iter().find(|row| ends(row, host, &s.repo, sha, from)).map(Row::why)
}

fn ends(row: &Row, host: &mut dyn Host, repo: &Path, sha: &str, from: &str) -> bool { fits(row, host, repo, sha) == Ok(false) && fits(row, host, repo, from) == Ok(true) }

/// End the rows that are over: the live version is past one, or its time is. Its asker hears of the end ahead, and at the end
/// once more, and the row holds through the pass that says so: only the next one lets go. -> the note for the tick's line.
pub(crate) fn settle(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, live: &str, now: u64) -> String {
    let (mut said, mut unread) = (String::new(), None);
    let rows = standing(s).unwrap_or_else(|e| { unread = Some(e); Vec::new() });
    for row in rows {
        let fit = fits(&row, host, &s.repo, live);
        if let Err(e) = &fit { unread = Some(format!("the row \"{}\": {e}", row.words())); }
        // A live version without the bad commit is not past the row: the next one may bring it.
        let past = matches!(fit, Ok(true)) && row.cure.iter().chain(&row.bad).any(|c| matches!(carries_live(host, &s.repo, c, live), Ok(true)));
        let (soon, over) = (format!("row-ends/{}-{}", row.name(), row.at), format!("row-over/{}-{}", row.name(), row.at));
        if !past && !state.standing_paged.contains(&over) {
            let ahead = AHEAD_S.min(row.until.saturating_sub(row.at) / 4);
            let (key, when) = if row.until <= now { (over, "is over: it holds through this pass of the release follower, and from the next one a version may bring what it kept off".to_owned()) }
                else if now >= row.until.saturating_sub(ahead) && !state.standing_paged.contains(&soon) { (soon, format!("ends at {} and holds until then; after it a version may bring what it keeps off", clock(row.until))) }
                else { continue };
            tell_asker(host, state, key.clone(), &row.actor, &format!("the row \"{}\" {when}. Its reason was: {}. If that still stands, say the same row again", row.words(), row.reason), now);
            state.standing_paged.insert(key);
            said.push_str(&format!("; the row \"{}\" {}", row.words(), if row.until <= now { "is over and holds through this pass" } else { "ends soon, its asker is told" }));
            continue;
        }
        let how = if past { "live is past it" } else { "its time is over" };
        if let Err(e) = std::fs::remove_file(place(s, &row)) { said.push_str(&format!("; the row \"{}\" is over and did not go ({e})", row.words())); continue; }
        state.standing_paged.retain(|key| *key != soon && *key != over);
        note(s, &row, how, now);
        said.push_str(&format!("; the row \"{}\" ended: {how}", row.words()));
    }
    let Some(why) = unread else { standing_ended(state, ROWS_KEY); return said };
    owe_standing(state, format!("{ROWS_KEY}{live:.12}"), format!("no new version goes live: a row of what may not go live does not read, and it may be about any commit ({why}). \
        The rows are the files in {}; mend or remove that one, and say its row again if it still stands", folder(s).display()), now);
    format!("{said}; a row of what may not go live does not read ({why}): nothing new goes live")
}

/// How long before a row's end its asker is told, or a quarter of the row's life where that is shorter.
const AHEAD_S: u64 = 3600;

fn note(s: &ReleaseFollowerSettings, row: &Row, what: &str, now: u64) {
    let kept = crate::append_jsonl_line(&s.estate_root.join("not-without.jsonl"), &serde_json::json!({"ts": now, "what": what, "row": row}));
    if let Err(e) = kept { eprintln!("fleet release follow: the row's history was not written: {e}"); }
}

/// The verbs' ask: a row to stand, as typed.
#[derive(Debug, Clone, Default)]
pub struct Ask<'a> { pub bad: Option<&'a str>, pub cure: Option<&'a str>, pub actor: &'a str, pub reason: &'a str, pub ttl_s: Option<u64> }

/// The release being switched that a row "`bad` without `cure`" would take back: the one on trial that it ends, or one asked for by
/// name, not live yet, that it does not fit. -> that release, and the words for the row's asker. What does not read says nothing: a
/// stop has to stand then too.
pub fn takes_back(s: &ReleaseFollowerSettings, host: &mut dyn Host, bad: &str, cure: Option<&str>, now: u64) -> Option<(String, String)> {
    let mut full = |sha: &str| git(host, &s.repo, &["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")]).ok();
    let row = Row { bad: Some(full(bad)?), cure: cure.and_then(full), actor: String::new(), reason: String::new(), at: now, until: now };
    let asks = open_intents(s, now).unwrap_or_default();
    let (sha, since) = match on_trial(&s.estate_root).filter(|(from, to, _)| ends(&row, host, &s.repo, to, from)) {
        Some((_, to, at)) => (to, at),
        None => {
            let live = front_live_sha(s).ok()?;
            asks.iter().find(|i| fits(&row, host, &s.repo, &i.sha) == Ok(false) && carries_live(host, &s.repo, &i.sha, &live) == Ok(false)).map(|i| (i.sha.clone(), i.ts))?
        }
    };
    let by = asks.iter().find(|i| i.sha == sha).map_or("picked by the follower itself".to_owned(), |i| format!("asked by {}", i.actor));
    let said = format!("THIS TAKES BACK {}, which is being switched since {}, {by}", short(&sha), clock(since));
    Some((sha, said))
}

/// Write a row, or write the same one anew with its cure or a later end. -> what stands now, and what of main fits it.
pub fn record(s: &ReleaseFollowerSettings, host: &mut dyn Host, ask: &Ask, now: u64) -> Result<String, String> {
    crate::release_follower::guard_estate(&s.estate_root)?;
    let (actor, reason) = (ask.actor.trim(), ask.reason.trim());
    if actor.is_empty() || reason.is_empty() { return Err("say who asks (--actor) and in one line why (--reason)".to_owned()); }
    let ttl = ask.ttl_s.unwrap_or(TTL_S);
    if !TTL_BOUNDS_S.contains(&ttl) { return Err(format!("--ttl {ttl} s is outside {} to {} s", TTL_BOUNDS_S.start(), TTL_BOUNDS_S.end())); }
    if ask.bad.is_none() && ask.cure.is_none() { return Err("name a commit".to_owned()); }
    let [bad, cure] = full_ids(s, host, [ask.bad, ask.cure])?;
    let row = Row { bad, cure, actor: actor.to_owned(), reason: reason.to_owned(), at: now, until: now.saturating_add(ttl) };
    if row.bad == row.cure { return Err("a commit is not its own cure".to_owned()); }
    let live = front_live_sha(s)?;
    if fits(&row, host, &s.repo, &live)? && row.cure.as_deref().map_or(Ok(false), |c| carries_live(host, &s.repo, c, &live))? {
        return Err(format!("live {} holds the cure already: nothing to hold back", short(&live)));
    }
    let was = standing(s)?.into_iter().find(|r| place(s, r) == place(s, &row));
    std::fs::create_dir_all(folder(s)).map_err(|e| format!("{}: {e}", folder(s).display()))?;
    crate::release_follower::save_json(&place(s, &row), &row)?;
    note(s, &row, "stands", now);
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let brings = row.bad.as_deref().is_some_and(|bad| matches!(stands_in(host, &s.repo, bad, &live, true), Ok(true)));
    let live_now = if brings { format!("; live {0} holds it already: its trial, if it still runs, ends by this row where the version before it is without it; after that only `fleetd tick release follow --take-back {0} --actor NAME --reason TEXT` takes it back", short(&live)) } else { String::new() };
    let next = newest_fit(s, host, &live, &tip)?.map_or_else(|| format!("no commit of main after live {} fits yet, so live stays", short(&live)),
        |(n, c)| format!("the newest of main that fits every row is {}, {n} behind its tip", short(&c)));
    Ok(format!("{}{}; {next}{live_now}", row.why(), was.map(|w| format!(" (in place of that of {}, until {})", w.actor, clock(w.until))).unwrap_or_default()))
}

/// The full ids of commits as they were typed. Main is read first: a commit may be a minute old. A remote that does not answer
/// stops nothing by itself, for a stop has to stand then too.
fn full_ids(s: &ReleaseFollowerSettings, host: &mut dyn Host, typed: [Option<&str>; 2]) -> Result<[Option<String>; 2], String> {
    let unread = read_main(s, host).err().map(|e| format!(" (main was not read: {e})")).unwrap_or_default();
    let mut full = |sha: &str| {
        if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(format!("{sha:?} is no commit id")); }
        git(host, &s.repo, &["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")]).map_err(|_| format!("{sha} is no commit of {}{unread}", s.repo.display()))
    };
    let [bad, cure] = typed;
    Ok([bad.map(&mut full).transpose()?, cure.map(&mut full).transpose()?])
}

/// The cure of `bad`, named where its finding ended (`fleet land unread fix`): the row that waits for one takes it. `bad` is the
/// commit of the row, or one that its landing brought. -> what stands now; None: no row waits for this cure.
pub fn name_cure(s: &ReleaseFollowerSettings, host: &mut dyn Host, bad: &str, cure: &str, actor: &str, now: u64) -> Result<Option<String>, String> {
    let waiting: Vec<Row> = standing(s)?.into_iter().filter(|r| r.bad.is_some() && r.cure.is_none()).collect();
    if waiting.is_empty() { return Ok(None); }
    let [Some(bad), cure] = full_ids(s, host, [Some(bad), Some(cure)])? else { return Ok(None) };
    let mut landed = |by: &str, commit: &str| git(host, &s.repo, &["log", "-1", "--format=%B", by]).is_ok_and(|m| m.lines().any(|l| l.starts_with(LAND_RECORD)))
        && history::brought(host, &s.repo, by).iter().any(|c| c == commit);
    let Some(row) = waiting.into_iter().find(|r| r.name() == bad || landed(r.name(), &bad) || landed(&bad, r.name())) else { return Ok(None) };
    if row.bad == cure { return Err("a commit is not its own cure".to_owned()); }
    let row = Row { cure, ..row };
    crate::release_follower::save_json(&place(s, &row), &row)?;
    note(s, &row, &format!("its cure was named by {actor}"), now);
    Ok(Some(row.why()))
}

/// Take a row away by hand, named by its first commit. -> what went.
pub fn drop_row(s: &ReleaseFollowerSettings, sha: &str, actor: &str, reason: &str, now: u64) -> Result<String, String> {
    if actor.trim().is_empty() || reason.trim().is_empty() { return Err("say who asks (--actor) and in one line why (--reason)".to_owned()); }
    let rows = standing(s)?;
    let mut named = rows.iter().filter(|r| sha.len() >= 7 && r.name().starts_with(sha));
    let (Some(row), None) = (named.next(), named.next()) else {
        return Err(format!("{sha} names no one row; these stand: {}", if rows.is_empty() { "none".to_owned() } else { rows.iter().map(Row::words).collect::<Vec<_>>().join(", ") }));
    };
    std::fs::remove_file(place(s, row)).map_err(|e| format!("{}: {e}", place(s, row).display()))?;
    note(s, row, &format!("taken away by {}: {}", actor.trim(), reason.trim()), now);
    Ok(format!("the row \"{}\" of {} is gone", row.words(), row.actor))
}
