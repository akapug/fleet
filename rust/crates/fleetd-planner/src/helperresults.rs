//! Two records that already exist are joined, and nothing new is written. The agent-cost fold reads each helper's transcript
//! as it grows ([`Seen`]: what the helper's own calls claimed and committed, and what the engine answered it), and the
//! engine writes each change it puts on main as a merge with a `Land-Record` line, and each one it takes out as a commit
//! that names it. So "went out again" is read from main itself, never from the helper.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transcriptrow;
use crate::settings::Settings;

/// How long after its landing a piece is watched for a take-out or a cure.
const WATCH_S: f64 = 24.0 * 3600.0;
/// The most names one helper keeps of each sort.
const KEPT: usize = 64;
/// The most commit calls one helper keeps.
const CALLS: usize = 512;
/// How long after a call a commit is that call's.
const CALL_S: f64 = 30.0;
const GIT_WAIT: Duration = Duration::from_secs(20);

/// What one helper's own transcript lines say it did, folded a line at a time.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Seen {
    /// Its last answer ended a turn, so a message from its parent after it is a new wake.
    ended: bool,
    woken: bool,
    /// It ran a commit or the way in itself.
    wrote: bool,
    entered: bool,
    /// Merge commits the engine answered it with and commit ids git printed to it.
    answers: BTreeSet<String>,
    shas: BTreeSet<String>,
    /// When it made each call that commits: a silent commit prints nothing, and is found by when it was made.
    calls: Vec<f64>,
}

fn keep(set: &mut BTreeSet<String>, word: &str) {
    if set.len() < KEPT { set.insert(word.to_owned()); }
}

fn hex(word: &str) -> bool { word.bytes().all(|b| b.is_ascii_hexdigit()) }

impl Seen {
    pub(crate) fn line(&mut self, raw: &[u8]) {
        let Ok(line) = std::str::from_utf8(raw) else { return };
        if line.contains("\"type\":\"tool_result\"") {
            self.printed(line);
        } else if line.contains("\"type\":\"tool_use\"") {
            if line.contains("fleet land enter") { (self.entered, self.wrote) = (true, true); }
            let commits = line.contains("git commit") || line.contains(" commit -");
            self.wrote |= commits;
            // A helper calls its own wrapper too (`commit(files, message)`).
            if (commits || line.contains("commit(")) && self.calls.len() < CALLS { self.calls.extend(transcriptrow::stamp_of(raw)); }
        } else if self.ended && line.contains("\"origin\":{\"kind\":\"coordinator\"") {
            self.woken = true;
        }
        if line.contains("\"type\":\"assistant\"") {
            self.ended = line.contains("\"stop_reason\":\"end_turn\"");
        }
    }

    /// `landed <sha> on main of ..` is the engine's answer, `[lane/x <sha>] subject` git's own after a commit.
    fn printed(&mut self, line: &str) {
        for (at, word) in line.match_indices("landed ") {
            let rest = &line[at + word.len()..];
            if let (Some(sha), Some(after)) = (rest.get(..40), rest.get(40..)) {
                if hex(sha) && after.starts_with(" on main of ") { keep(&mut self.answers, &sha[..10]); }
            }
        }
        for opened in ["[lane/", "[detached HEAD "] {
            for (at, _) in line.match_indices(opened) {
                let Some((inside, after)) = line[at + 1..].split_once(']') else { continue };
                let Some(sha) = inside.rsplit(' ').next() else { continue };
                if inside.len() < 200 && (7..=40).contains(&sha.len()) && hex(sha) && after.starts_with(' ') { keep(&mut self.shas, sha); }
            }
        }
    }
}

/// One helper as the fold holds it.
pub(crate) struct Helper<'a> {
    pub kind: &'a str,
    pub model: &'a str,
    pub session: &'a str,
    pub first_at: f64,
    pub last_at: f64,
    /// Whether its meta file says it ended.
    pub finished: bool,
    pub tokens: u64,
    pub seen: Option<&'a Seen>,
}

/// One change the engine put on main, and what became of it.
#[derive(Debug, Default)]
pub(crate) struct Piece {
    change: String,
    author: String,
    merge: String,
    at: f64,
    commits: Vec<String>,
    /// When each of them was made, and by which seats.
    times: Vec<f64>,
    seats: BTreeSet<String>,
    sessions: BTreeSet<String>,
    out: bool,
    cured: bool,
}

struct Commit<'a> {
    sha: &'a str,
    parents: Vec<&'a str>,
    at: f64,
    seat: &'a str,
    session: &'a str,
    body: &'a str,
    record: Option<Value>,
}

const FORMAT: &str = "--format=%x1e%H%x1f%P%x1f%ct%x1f%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)%x1f%(trailers:key=Fleet-Session,valueonly,separator=%x2C)%x1f%B";

/// The landed changes of one main, from its log in [`FORMAT`], newest commit first as git prints it.
pub(crate) fn pieces(log: &str) -> Vec<Piece> {
    let commits: Vec<Commit> = log.split('\u{1e}').filter_map(|one| {
        let mut f = one.splitn(6, '\u{1f}');
        let (sha, parents, at, seat, session, body) = (f.next()?, f.next()?, f.next()?.parse().ok()?, f.next()?, f.next()?, f.next()?);
        let record = body.lines().rev().find_map(|l| l.strip_prefix("Land-Record: "))
            .and_then(|j| fleetd_infra::json::decode(j.as_bytes()).ok());
        Some(Commit { sha, parents: parents.split_whitespace().collect(), at, seat, session, body, record })
    }).collect();
    let by_sha: HashMap<&str, usize> = commits.iter().enumerate().map(|(i, c)| (c.sha, i)).collect();
    // Main's own line: what no change brought.
    let mut trunk = HashSet::new();
    let mut next = (!commits.is_empty()).then_some(0);
    while let Some(i) = next {
        trunk.insert(i);
        next = commits[i].parents.first().and_then(|p| by_sha.get(p)).copied();
    }
    let (mut taken, mut out): (HashSet<usize>, Vec<Piece>) = (HashSet::new(), Vec::new());
    for merge in commits.iter().rev().filter(|c| c.parents.len() == 2) {
        let Some(rec) = merge.record.as_ref().filter(|r| r["undoes"].is_null()) else { continue };
        let word = |k: &str| rec[k].as_str().unwrap_or("").to_owned();
        let mut piece = Piece { change: word("change"), author: word("author"), merge: merge.sha.to_owned(), at: merge.at, ..Piece::default() };
        let mut walk = vec![merge.parents[1]];
        while let Some(sha) = walk.pop() {
            let Some(&i) = by_sha.get(sha) else { continue };
            if trunk.contains(&i) || !taken.insert(i) { continue; }
            let c = &commits[i];
            walk.extend(c.parents.iter().copied());
            if c.parents.len() < 2 {
                piece.commits.push(c.sha.to_owned());
                piece.times.push(c.at);
                if !c.seat.trim().is_empty() { piece.seats.insert(c.seat.trim().to_owned()); }
                if !c.session.trim().is_empty() { piece.sessions.insert(c.session.trim().to_owned()); }
            }
        }
        out.push(piece);
    }
    for piece in &mut out {
        let names: Vec<&str> = piece.commits.iter().map(String::as_str).chain([piece.merge.as_str()]).filter_map(|s| s.get(..9)).collect();
        let reverts: Vec<_> = names.iter().map(|n| format!("This reverts commit {n}")).collect();
        for c in commits.iter().filter(|c| c.at >= piece.at && c.at <= piece.at + WATCH_S && c.sha != piece.merge) {
            let undo = c.record.as_ref().is_some_and(|r| r["undoes"].as_str() == Some(&piece.change))
                || reverts.iter().any(|text| c.body.contains(text));
            piece.out |= undo;
            piece.cured |= !undo && c.record.is_none() && c.parents.len() == 1 && repairs(c.body)
                && !c.seat.trim().is_empty() && c.seat.trim() != piece.author && !piece.seats.contains(c.seat.trim())
                && !piece.commits.iter().any(|s| s == c.sha)
                && (names.iter().any(|n| c.body.contains(n)) || piece.commits.first().is_some_and(|tip| c.parents[0] == tip));
        }
    }
    out
}

/// Each session's committing calls in time order, as (when, which helper): a commit is the latest call's before it, and
/// one helper's alone.
fn calls<'a>(helpers: &[Helper<'a>]) -> HashMap<&'a str, Vec<(f64, usize)>> {
    let mut out: HashMap<&str, Vec<(f64, usize)>> = HashMap::new();
    for (i, h) in helpers.iter().enumerate() {
        let Some(seen) = h.seen.filter(|s| s.wrote) else { continue };
        out.entry(h.session).or_default().extend(seen.calls.iter().map(|at| (*at, i)));
    }
    for made in out.values_mut() { made.sort_by(|a, b| a.0.total_cmp(&b.0)); }
    out
}

/// Whose call made the commit of this time: a commit's time is whole seconds, a record's is not.
fn maker(calls: &[(f64, usize)], at: f64) -> Option<usize> {
    let before = calls.partition_point(|(from, _)| from.floor() <= at);
    calls[..before].last().filter(|(from, _)| at <= from + CALL_S).map(|(_, who)| *who)
}

fn did(i: usize, h: &Helper, seen: &Seen, piece: &Piece, calls: &HashMap<&str, Vec<(f64, usize)>>) -> bool {
    // A commit says whose session made it: another session's helper only read about it.
    if !piece.sessions.is_empty() && !piece.sessions.contains(h.session) { return false; }
    (seen.entered && seen.answers.iter().any(|a| piece.merge.starts_with(a.as_str())))
        || seen.shas.iter().any(|s| piece.commits.iter().any(|c| c.starts_with(s.as_str())))
        || (!piece.sessions.is_empty() && calls.get(h.session).is_some_and(|made| piece.times.iter().any(|t| maker(made, *t) == Some(i))))
}

/// Whether a commit's subject says it repairs something: a later commit that only quotes an id is no cure.
fn repairs(body: &str) -> bool {
    let subject = body.lines().next().unwrap_or("").to_ascii_lowercase();
    ["fix", "cure", "revert"].iter().any(|w| subject.starts_with(w)) || subject.contains(" cure")
}

#[derive(Default)]
struct Row {
    ended: u64,
    landed: u64,
    out: u64,
    cured: u64,
    unknown: u64,
    woken: u64,
    tokens: Vec<f64>,
    minutes: Vec<f64>,
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    (n > 0).then(|| (values[(n - 1) / 2] + values[n / 2]) / 2.0)
}

/// The table's lines.
pub(crate) fn table(helpers: &[Helper], pieces: &[Piece], now: f64) -> Vec<String> {
    let mut rows: BTreeMap<(&str, &str), Row> = BTreeMap::new();
    let (mut running, mut young) = (0u64, HashSet::new());
    let made = calls(helpers);
    for (i, h) in helpers.iter().enumerate() {
        if !h.finished {
            running += 1;
            continue;
        }
        let row = rows.entry((h.kind, h.model)).or_default();
        row.ended += 1;
        let Some(seen) = h.seen else { row.unknown += 1; continue };
        row.woken += u64::from(seen.woken);
        let mine: Vec<&Piece> = pieces.iter().filter(|p| did(i, h, seen, p, &made)).collect();
        if mine.is_empty() {
            // It committed, and no main read here holds a thing of its own.
            row.unknown += u64::from(seen.wrote);
            continue;
        }
        row.landed += 1;
        young.extend(mine.iter().filter(|p| !p.out && now - p.at < WATCH_S).map(|p| p.merge.as_str()));
        let taken_out = mine.iter().any(|p| p.out);
        row.out += u64::from(taken_out);
        row.cured += u64::from(!taken_out && mine.iter().any(|p| p.cured));
        if !seen.woken {
            row.tokens.push(h.tokens as f64 / mine.len() as f64);
            row.minutes.push((h.last_at - h.first_at) / 60.0 / mine.len() as f64);
        }
    }
    let mut out = vec![format!("  {:<14} {:<26} {:>6} {:>7} {:>5} {:>4} {:>6} {:>9} {:>10} {:>10} {:>6}",
        "kind", "model", "ended", "landed", "good", "out", "cured", "not-known", "tok/piece", "min/piece", "woken")];
    for ((kind, model), mut r) in rows {
        let tokens = median(&mut r.tokens).map_or("-".into(), crate::agentcost::fmt_k);
        let minutes = median(&mut r.minutes).map_or("-".into(), |m| format!("{m:.0}"));
        out.push(format!("  {kind:<14} {model:<26} {:>6} {:>7} {:>5} {:>4} {:>6} {:>9} {tokens:>10} {minutes:>10} {:>6}",
            r.ended, r.landed, r.landed - r.out - r.cured, r.out, r.cured, r.unknown, r.woken));
    }
    out.push("columns count helpers that ended. landed: a change it committed or entered is on main. out: one of them was taken out within 24 h. cured: a seat that wrote none of it committed a fix that names it or stands on it. good: the rest of landed.".into());
    out.push("not-known: it committed, and nothing of it was found on a main read here (not landed yet, another project, or not joined). woken: its parent sent it more after it had ended a turn; the medians leave those out.".into());
    if !young.is_empty() { out.push(format!("{} landed pieces are younger than 24 h: they can still go out or be cured", young.len())); }
    if running > 0 { out.push(format!("{running} helpers have not ended and are not counted")); }
    out.push("a cure that names no commit is not seen. Helpers that run as their own process (headless qwen, agy, codex) are not here: UNKNOWN.".into());
    out
}

/// Each main the landing engine writes (land.next.projects), at this machine's checkout of it, since `since`:
/// (checkouts read, pieces, what could not be read).
pub(crate) fn mains(root: &Path, s: &Settings, since: f64) -> (Vec<String>, Vec<Piece>, Vec<String>) {
    let registry = fleetd_infra::fs::read_no_follow(&root.join("registry.json"), 4 << 20, true)
        .ok()
        .and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
        .unwrap_or(Value::Null);
    let (mut read, mut all, mut unread) = (Vec::new(), Vec::new(), Vec::new());
    for row in s.words("land.next.projects") {
        let Some((name, spec)) = row.split_once('=') else { continue };
        let trunk = fleetd_infra::json::decode::<Value>(spec.as_bytes()).ok().and_then(|v| v["trunk"].as_str().map(str::to_owned));
        let (Some(path), Some(trunk)) = (registry["projects"][name.trim()]["path"].as_str(), trunk) else {
            unread.push(format!("{name}: no checkout or trunk named"));
            continue;
        };
        let ran = fleetd_infra::child::bounded(
            Command::new("git").arg("-C").arg(path).args(["log", &format!("--max-age={}", since.max(0.0) as u64), FORMAT, &format!("origin/{trunk}"), "--"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null"), None, GIT_WAIT);
        match ran {
            Ok(got) if got.ok() => {
                all.extend(pieces(&String::from_utf8_lossy(&got.out)));
                read.push(path.to_owned());
            }
            _ => unread.push(format!("{name}: git log of origin/{trunk} in {path} failed")),
        }
    }
    (read, all, unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: f64 = 3600.0;

    fn sha(c: char) -> String { std::iter::repeat_n(c, 40).collect() }

    fn commit(id: char, parents: &str, at: f64, seat: &str, body: &str) -> String {
        let parents: Vec<String> = parents.chars().map(sha).collect();
        format!("\u{1e}{}\u{1f}{}\u{1f}{at}\u{1f}{seat}\u{1f}sess\u{1f}{body}\n", sha(id), parents.join(" "))
    }

    fn land(change: &str, undoes: Option<&str>) -> String {
        format!("land {change}\n\nLand-Record: {}", serde_json::json!({"change": change, "author": "ann", "undoes": undoes}))
    }

    fn said(id: char) -> Vec<u8> {
        let printed = format!("[lane/x {}] fix", &sha(id)[..11]);
        serde_json::json!({"type": "tool_result", "content": printed}).to_string().into_bytes()
    }

    #[test]
    fn a_landed_piece_that_was_taken_out_or_cured_does_not_count_as_good() {
        // Three changes land; the first is taken out, another seat cures the second, the third stands.
        let log = [
            commit('9', "8", 700.0, "bob", &format!("fix: cure {}", &sha('4')[..12])),
            commit('8', "7", 600.0, "", &land("undo lane/a", Some("lane/a"))),
            commit('7', "56", 500.0, "", &land("lane/c", None)),
            commit('6', "5", 450.0, "ann", "feat: c"),
            commit('5', "34", 400.0, "", &land("lane/b", None)),
            commit('4', "3", 350.0, "ann", "feat: b"),
            commit('3', "12", 300.0, "", &land("lane/a", None)),
            commit('2', "1", 250.0, "ann", "feat: a"),
            commit('1', "", 200.0, "", "base"),
        ].concat();
        let pieces = pieces(&log);
        assert_eq!(pieces.len(), 3, "{pieces:?}");
        let seen: Vec<Seen> = ['2', '4', '6'].iter().map(|c| { let mut s = Seen::default(); s.line(&said(*c)); s }).collect();
        let helpers: Vec<Helper> = seen.iter().map(|s| Helper { kind: "build", model: "claude-sonnet-5-6", session: "sess", first_at: 0.0,
            last_at: 600.0, finished: true, tokens: 2000, seen: Some(s) }).collect();
        let lines = table(&helpers, &pieces, 48.0 * HOUR);
        let row: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(row, ["build", "claude-sonnet-5-6", "3", "3", "1", "1", "1", "0", "2.0k", "10", "0"], "{lines:#?}");
    }

    #[test]
    fn a_helper_is_read_from_its_own_calls_and_answers() {
        use serde_json::json;
        let mut s = Seen::default();
        let landed = format!("landed {} on main of p in 3 ms: lane/lane-x (abc)", sha('a'));
        let own = json!([{"type": "tool_use", "input": {"command": "git commit -qm a; fleet land enter"}}]);
        for line in [
            json!({"type": "assistant", "timestamp": "2026-12-23T00:00:00Z", "message": {"content": own, "stop_reason": "tool_use"}}),
            json!({"type": "user", "content": [{"type": "tool_result", "content": landed}]}),
            json!({"type": "assistant", "message": {"content": [], "stop_reason": "end_turn"}}),
            json!({"type": "user", "origin": {"kind": "coordinator"}, "message": {"content": "and now this"}}),
        ] {
            s.line(line.to_string().as_bytes());
        }
        assert!(s.wrote && s.entered && s.woken);
        assert_eq!(s.answers.first().map(String::as_str), Some("aaaaaaaaaa"));
        assert_eq!(s.calls.len(), 1);
    }
}
