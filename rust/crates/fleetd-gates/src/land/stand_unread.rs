//! `fleet land unread`: what is on main owed a reading.

use fleetd_land::desk;
use fleetd_land::kinds::Fault;
use fleetd_land::kinds::Oid;
use fleetd_land::seams::Time;
use fleetd_land::seams::Wall;
use fleetd_land::unread_book;
use fleetd_land::unread_book::Book;
use fleetd_land::right;
use fleetd_land::unread;
use fleetd_land::words;
use serde::Deserialize;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use super::stand::*;

/// The part of the settings that says how a project's landed changes are read. The count needs nothing else of them.
#[derive(Deserialize)]
pub(super) struct Reads {
    unread: Option<unread::Settings>,
}

pub(super) fn reads(home: &Path, name: &str) -> Result<(PathBuf, Option<unread::Settings>), Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = match std::fs::read(&path) { // fail-open-allow: only a file that is not there is passed over
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((path, None)),
        read => read.map_err(io(&path))?, // fail-open-allow: the error goes out with its path
    };
    let Reads { mut unread } = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    if let Some(s) = unread.as_mut() {
        records_in_front(s, home);
    }
    Ok((path, unread))
}

pub(super) fn records_in_front(s: &mut unread::Settings, home: &Path) {
    let dir = home.join("_global").join("fleetd-front/seats");
    let seats: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok().and_then(|n| n.strip_suffix(".json").map(str::to_owned)))
        .collect();
    let mut front: Vec<(String, String)> = with_facts(home, |facts| seats.iter().filter_map(|seat| {
        let family = right::family_of(seat, facts)?;
        let said = s.family(seat);
        (if family == "claude" { said != Some("claude") } else { said.is_none() }).then(|| (seat.clone(), family))
    }).collect());
    front.sort_by_key(|(seat, _)| std::cmp::Reverse(seat.len()));
    s.families.splice(0..0, front);
}

/// Opens the book, which keeps a count when the last is a beat old, and says when to look again.
pub(super) fn count_unread(home: &Path, name: &str, ended: &dyn Fn(unread_book::Found, Oid, String) -> Result<(), Fault>) -> Result<u64, Fault> {
    let now = Wall.now_ms();
    let Some(s) = reads(home, name)?.1 else { return Ok(now + unread_book::BEAT_MS) };
    let book = Book::open(&s, &desk::log_of(home, name), name, now)?;
    for (finding, cure, line) in book.cured() {
        ended(finding, cure, line)?;
    }
    // With commits of main still to look at no count was kept: look again at once.
    Ok(book.counted_at().map_or(now, |at| now.max(at + unread_book::BEAT_MS)))
}

/// How many of the first rank nobody of another family has read: the count `fleet land unread` lists, by the same reading of the record and the log (`unread_book::kept_with_whole`, which asks no git and keeps nothing).
pub(super) fn first_rank_unread(home: &Path, name: &str) -> Result<Option<(usize, String)>, Fault> {
    let Some(s) = reads(home, name)?.1 else { return Ok(None) };
    let (log, now) = (desk::log_of(home, name), Wall.now_ms());
    let (count, counted_whole_ms) = unread_book::kept_with_whole(&s, &log, now)?;
    let whole = counted_whole_ms
        .map_or("main was never read whole, so it can be too low".to_owned(), |at| format!("main read whole {} min ago", now.saturating_sub(at) / 60_000));
    let less = count.unread.iter().filter(|c| c.rank > 0 && !c.dangers.is_empty()).count();
    let whole = if less > 0 { format!("{less} of a lower rank, {whole}") } else { whole };
    Ok(Some((count.unread.iter().filter(|c| c.rank == 0).count(), whole)))
}

/// The same words for a seat whose key the front proved.
pub(super) fn unread_signed(home: &Path, name: &str, by: &str, words: &[&str], seal: &Seal, wait: Duration) -> Result<(bool, Vec<String>), Fault> {
    let send = |ask| hand_over(home, name, ask, seal, wait).map(|(done, lines)| Said { done, lines });
    unread(home, name, by, words, &send).map(|said| (said.done, said.lines))
}

/// The list and the line read; the other words are orders, for the log has one writer.
pub(super) fn unread(home: &Path, name: &str, by: &str, words: &[&str], send: &dyn Fn(Asks) -> Result<Said, Fault>) -> Result<Said, Fault> {
    let (path, s) = reads(home, name)?;
    let s = s.ok_or_else(|| Fault(format!("{}: missing field `unread`", path.display())))?;
    let now = Wall.now_ms();
    let book = Book::open(&s, &desk::log_of(home, name), name, now)?;
    if book.missing > 0 {
        eprintln!("{} commits of main are not looked at yet, so this is too low. Next: ask again", book.missing);
    }
    let count = book.count();
    let (by, project) = (by.to_owned(), name.to_owned());
    let family = || s.family(&by).map(str::to_owned).ok_or_else(|| Fault(format!("the family of {by:?} is not known. Next: name it in unread.families in {}", path.display())));
    let whole = |c: &unread::Change, second: bool| {
        let commits: Vec<&str> = c.commits.iter().map(|o| &o.as_str()[..12]).collect();
        let kinds: Vec<&str> = c.dangers.iter().map(String::as_str).collect();
        // A change the book names among the landings (a second reading) was read already: it has no lines owed.
        let what = if second {
            if kinds.is_empty() { String::new() } else { format!(" (touches {})", kinds.join("/")) }
        } else if kinds.is_empty() {
            format!(" ({} lines)", c.lines)
        } else {
            format!(" ({} lines, touches {})", c.lines, kinds.join("/"))
        };
        format!("{} by {} {}: {}{} commits {}", &c.id.as_str()[..12], c.seat, utc_day(c.came_ms), c.subject, what, commits.join(" "))
    };
    let answer = |c: unread::Change, fix: Option<Oid>, why: String| {
        let own = family()?;
        if s.family(&c.seat) == Some(&own) {
            return Err(Fault(format!("{by} and {} are both {own}: another family reads this change", c.seat)));
        }
        send(Asks::ReadAfter { project: project.clone(), change: c.id, commits: c.commits, by: by.clone(), family: own, fix, why })
    };
    match words {
        [] => {
            // What is owed: the first rank to zero, and the day's sample of the rest, each with who read it.
            // The rest of the unread is no debt and is not listed.
            let sample = unread::sample(count, &s, &project, now);
            let held: std::collections::HashMap<&str, &(String, u64)> =
                count.unread.iter().filter_map(|c| c.held.as_ref().map(|h| (c.id.as_str(), h))).collect();
            let in_hand = |id: &str| held.get(id).map_or(String::new(), |(who, until)| format!(" [{who} has it until {}]", utc_day(*until)));
            let drawn = |l: &unread::Landing| {
                let commits: Vec<&str> = l.commits.iter().map(|o| &o.as_str()[..12]).collect();
                let kinds: Vec<&str> = l.dangers.iter().map(String::as_str).collect();
                let seen = if l.read_by.is_empty() { "unread".to_owned() } else { format!("read by {}", l.read_by.join(", ")) };
                let found = l.found_ms.map_or(String::new(), |at| format!("; found {}", utc_day(at)));
                format!(
                    "{} by {} {}: {}{} commits {}; {seen}{}{}",
                    &l.id.as_str()[..12],
                    l.seat,
                    utc_day(l.came_ms),
                    l.subject,
                    if kinds.is_empty() { String::new() } else { format!(" (touches {})", kinds.join("/")) },
                    commits.join(" "),
                    in_hand(l.id.as_str()),
                    found
                )
            };
            let mut lines = vec![unread::line(count, &s, &project, now)];
            // Read with something found, and no cure committed yet: read, so asked of nobody again, and not clean.
            let found = book.found();
            if !found.is_empty() {
                let (under_way, nobody, why) = cure_split(&found, home);
                if let Some(why) = why {
                    lines.push(why);
                }
                for (says, these) in [("found, cure under way", under_way), ("found, nobody cures it yet", nobody)] {
                    if !these.is_empty() {
                        lines.push(format!("{says}: {}", these.len()));
                    }
                    let aged = says.contains("nobody");
                    lines.extend(these.iter().enumerate().map(|(n, f)| {
                        let age = if aged { format!(", {} h ago", now.saturating_sub(f.at_ms) / 3_600_000) } else { String::new() };
                        format!("  {}: {} by {}{age}: {}", n + 1, &f.change.id.as_str()[..12], f.by, f.why.replace('\n', " "))
                    }));
                }
                lines.push("fleet land unread fix CHANGE COMMIT WHY... ends one".into());
            }
            lines.extend(count.unread.iter().filter(|c| c.rank == 0).map(|c| whole(c, false) + &c.held.as_ref().map_or(String::new(), |(who, until)| format!(" [{who} has it until {}]", utc_day(*until)))));
            if s.sample_a_day > 0 {
                lines.push(format!("sample of today ({}):", sample.today.len()));
                lines.extend(sample.today.iter().map(|l| drawn(l)));
                lines.push(format!("sample of yesterday ({}):", sample.yesterday.len()));
                lines.extend(sample.yesterday.iter().map(|l| drawn(l)));
                lines.push(format!("sample, last 7 days: read {}, found {}", sample.week_read, sample.week_found));
            }
            let doubles = book.finding_doubles(now);
            lines.push(format!("findings, last 7 days: {} posted, {} double findings, {} double cures", doubles.findings, doubles.double_findings, doubles.double_cures));
            Ok(Said { done: true, lines })
        }
        ["--line"] => Ok(Said { done: true, lines: vec![unread::line(count, &s, &project, now)] }),
        ["next", "--more"] | ["next"] => {
            let more = words.contains(&"--more");
            let offers = unread::offers(count, &s, &by, now)?;
            let mut said = send(Asks::Next { project: project.clone(), offers, by: by.clone(), family: family()?, hold_ms: s.hold_ms, more })?;
            // What was handed is a change of the unread, or — `unread.second` — a landing the book names read already.
            let first = said.lines.first().map(String::as_str);
            let owed = first.and_then(|id| count.unread.iter().find(|c| c.id.as_str() == id));
            let named = first.filter(|_| owed.is_none()).and_then(|id| book.named(id).ok());
            if let Some((c, second)) = owed.map(|c| (c, false)).or_else(|| named.as_ref().map(|c| (c, true))) {
                let ids: Vec<&str> = c.commits.iter().map(Oid::as_str).collect();
                said.lines = vec![
                    whole(c, second),
                    format!("read: git -C {} show --remerge-diff {}", s.repo.display(), ids.join(" ")),
                    format!("then: fleet land unread clean {0}, or commit the cure, land it, and: fleet land unread fix {0} COMMIT WHY", &c.id.as_str()[..12]),
                    format!("it is yours for {} min", s.hold_ms / 60_000),
                ];
                if let Some(note) = unread_empty_not_a_switch_note(&s.repo, &ids) {
                    said.lines.push(note);
                }
                said.lines.extend(words::READ_HOW.trim_start().lines().map(String::from));
            }
            Ok(said)
        }
        ["clean", change] => {
            answer(book.named(change)?, None, String::new())
        }
        ["clean", change, why @ ..] if reason(why).is_some() => {
            let why = reason(why).unwrap_or_default();
            let file = fleetd_land::unread::names_file(&why);
            let named = book.named(change)?;
            let mut said = answer(named.clone(), None, String::new())?;
            if said.done {
                let words = why.chars().any(char::is_alphanumeric).then_some(why);
                let tip = named.id.as_str().to_owned();
                match send(Asks::Read { project: project.clone(), tip, by: by.clone(), said: None, why: words }) {
                    Ok(read) => said.lines.extend(read.lines),
                    Err(Fault(why)) => said.lines.push(why),
                }
            }
            if said.done && !file {
                said.lines.push(fleetd_land::words::READ_BARE.into());
            }
            Ok(said)
        }
        // Something was found and its cure is not a commit yet: the same ReadAfter row, with the why and no fix. It stands
        // under "found, cure under way" until `fix CHANGE COMMIT WHY` ends it, and never as clean.
        ["found", change, why @ ..] if reason(why).is_some() => {
            answer(book.named(change)?, None, reason(why).unwrap_or_default())
        }
        ["found", ..] => {
            Err(Fault("found owes a WHY that names the lane or seat that cures it. Next: fleet land unread found CHANGE WHY...".into()))
        }
        ["fix", change, commit, why @ ..] if reason(why).is_some() => {
            let named = book.found_named(change)?;
            answer(named, Some(book.commit(commit)?), reason(why).unwrap_or_default())
        }
        _ => Err(Fault(UNREAD.into())),
    }
}

pub(super) const UNREAD: &str = "usage: fleet land unread [--line | --in SHA | next [--more] | clean CHANGE | found CHANGE WHY... | fix CHANGE COMMIT WHY...] [--repo DIR]\nWhat is on main owed a reading: the first rank to zero, and a sample of the day's other landings. --in SHA lists flagged changes up to SHA that nobody of another family has read yet (exit 0 if none, exit 1 if any). next gives you one and keeps it for you a while; next --more gives the next change that nobody holds, also when you hold others, so helpers of one agent read side by side; clean says nothing was found, found CHANGE WHY... says something was found and names the lane or seat that cures it, and fix CHANGE COMMIT WHY... ends it with the cure's commit. A finding is a commit of your own.";

/// The sweep reads a finding older than this and nobody cures it yet once a beat ([crate::land::stand_clerk::UNREAD_EVERY_MS]).
pub(super) const UNREAD_AGED_MS: u64 = 4 * 3_600_000;

pub(super) fn cure_split<'a>(found: &'a [unread_book::Found], home: &Path) -> (Vec<&'a unread_book::Found>, Vec<&'a unread_book::Found>, Option<String>) {
    let mut named = vec![false; found.len()];
    let rows = fleetd_tasks::Tasks::open(&home.join("_global")).visit_open_rows(|row| {
        let id = row.get("id").and_then(serde_json::Value::as_str).unwrap_or_default();
        let text = serde_json::to_string(row).unwrap_or_default();
        // What a row said before the finding is no cure of it: the author's own row says "landed, SHA".
        let since = |at: Option<&serde_json::Value>, f: &unread_book::Found| at.and_then(serde_json::Value::as_f64).is_some_and(|s| s * 1000.0 >= f.at_ms as f64);
        for (f, named) in found.iter().zip(&mut named) {
            let later = || {
                let next = row.get("next").filter(|_| since(row.get("next_at"), f));
                let said = row.get("comments").and_then(serde_json::Value::as_array).into_iter().flatten().filter(|c| since(c.get("at"), f));
                next.into_iter().chain(said).map(ToString::to_string).collect::<String>()
            };
            let said = if row.get("created").is_none() || since(row.get("created"), f) { text.clone() } else { later() };
            let names_commit = std::iter::once(&f.change.id).chain(&f.change.commits).any(|o| said.contains(&o.as_str()[..12]));
            *named |= names_commit || (!id.is_empty() && f.why.split(|c: char| !c.is_ascii_alphanumeric() && c != '/').any(|w| w == id));
        }
    });
    let why = rows.as_ref().err().map(|e| format!("the tasks could not be read, so which of these nobody cures is not known: {e}"));
    let (mut under_way, mut nobody) = (Vec::new(), Vec::new());
    for (f, named) in found.iter().zip(&named) {
        if *named || rows.is_err() || f.why.contains("lane/") { under_way.push(f); } else { nobody.push(f); }
    }
    (under_way, nobody, why)
}

/// Month, day, hour and minute.
pub(super) fn utc_day(ms: u64) -> String {
    fleetd_infra::time::epoch_ts((ms / 1000) as i64).get(5..16).unwrap_or_default().replace('T', " ") + "Z"
}
