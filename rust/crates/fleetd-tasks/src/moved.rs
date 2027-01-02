
use crate::record::{closed, Record, s, Row};
use crate::verbs::{flag, Say};
use crate::{argv, Caller, Tasks};
use serde_json::{Map, Value};

/// The most lines one look prints.
const LINES_MAX: usize = 60;
/// The most threads past their date the one line of them names.
const LATE_MAX: usize = 40;
/// How far back a seat's first look reads.
const FIRST_LOOK_S: f64 = 86_400.0;
/// How long an ask a seat owes may stand before it is past its date: the half hour `fleet chat pending` gives an ask.
const ASK_LATE_S: f64 = 1_800.0;
/// The kind of the asks the seat sent: they stand below every other thread, and their line keeps its names.
const ASKS_SENT: &str = "asks I sent";
const ROWS_FOLLOWED: &str = "rows I follow";
/// How long after the seat's last comment on a row of somebody else still counts as following it.
const FOLLOW_WINDOW_S: f64 = 259_200.0;
const USAGE: &str = "usage: fab task list --mine --moved [--since 30m|2h|1d|ISO-TIME]";

/// One thread: a row, an ask, a helper or a timer.
pub struct Thread {
    pub kind: &'static str,
    pub name: String,
    /// Its state in a word.
    pub state: String,
    /// What happened on it, each with the Unix second; [`words`] keeps those after the last look.
    pub events: Vec<(f64, String)>,
    /// Why it is past its date, when it is.
    pub late: Option<String>,
    /// Who has the next step.
    pub next: String,
}

/// The first line of `text`, whitespace folded, at most `max` characters.
fn cut(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { return flat; }
    flat.chars().take(max.saturating_sub(3)).collect::<String>() + "..."
}

fn landing_words(word: &str, evidence: &str) -> Option<String> {
    let (at, named) = evidence.split_once(" and its message names ")?;
    let sha = at.split_once("commit ")?.1.split_whitespace().next()?;
    let subject = named.split_once(": ")?.1.trim();
    let revert = if at.ends_with("as a revert") { ", taken back" } else { "" };
    (!subject.is_empty()).then(|| format!("{word} {}{revert}: {subject}", sha.get(..12).unwrap_or(sha)))
}

fn age(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..=119 => format!("{s}s"),
        120..=7_199 => format!("{}m", s / 60),
        7_200..=172_799 => format!("{}h", s / 3_600),
        _ => format!("{}d", s / 86_400),
    }
}

/// The page: the reads that failed, then the rows, then the seat's other threads, then the asks it sent; in each, those
/// that moved after `since` (newest first). Those past their date with nothing new share one line, a name and an age each:
/// they are the same from look to look. A count of the quiet ones ends it. `head` opens
/// the first line. At most [`LINES_MAX`] lines; a cut says what it left out.
/// Chat stamps whole seconds, so a chat thread compares against `since.floor()`: a fractional last look never drops a
/// message arriving later in the same second.
pub fn words(head: &str, since: f64, now: f64, threads: &[Thread], unknown: &[String]) -> Vec<String> {
    let news = |t: &Thread| {
        let whole_s = matches!(t.kind, "asks I owe" | ASKS_SENT);
        let new: Vec<&(f64, String)> = t.events.iter().filter(|(at, _)| if whole_s { *at >= since.floor() } else { *at > since }).collect();
        new.iter().max_by(|a, b| a.0.total_cmp(&b.0)).map(|(at, what)| (*at, what.clone(), new.len() - 1))
    };
    let line = |t: &Thread, said: String| {
        let next = cut(&t.next, if t.kind == ASKS_SENT { 400 } else { 90 });
        format!("{} | {} | {said} | {next}", cut(&t.name, 40), cut(&t.state, 24))
    };
    let rank = |t: &Thread| match t.kind { "rows" => 0u8, ASKS_SENT => 2, ROWS_FOLLOWED => 3, _ => 1 };
    // Each line with its place: the kind's rank, and when it moved.
    let mut body: Vec<(u8, f64, String)> = Vec::new();
    let mut late: Vec<(u8, String)> = Vec::new();
    let mut quiet: Vec<(&str, usize)> = Vec::new();
    for thread in threads {
        let past = thread.late.as_deref().map(|why| format!("; {why}")).unwrap_or_default();
        match news(thread) {
            Some((at, what, more)) => {
                let more = if more > 0 { format!(" (+{more} more)") } else { String::new() };
                body.push((rank(thread), at, line(thread, format!("{} ago {}{more}{past}", age(now - at), cut(&what, 100)))));
            }
            None => match &thread.late {
                Some(why) => {
                    let whom = if thread.kind == ASKS_SENT { format!(", {}", cut(thread.next.split(';').next().unwrap_or_default(), 60)) } else { String::new() };
                    late.push((rank(thread), format!("{} ({why}{whom})", cut(&thread.name, 40))));
                }
                None => match quiet.iter_mut().find(|(kind, _)| *kind == thread.kind) {
                    Some((_, n)) => *n += 1,
                    None => quiet.push((thread.kind, 1)),
                },
            },
        }
    }
    body.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
    late.sort_by_key(|(rank, _)| *rank);
    let (moved_n, late_n, quiet_n) = (body.len(), late.len(), quiet.iter().map(|(_, n)| n).sum::<usize>());
    let mut out = vec![format!("{head}: {moved_n} moved, {late_n} more past their date, {quiet_n} quiet")];
    out.extend(unknown.iter().map(|u| format!("UNKNOWN: {}", cut(u, 200))));
    let room = LINES_MAX.saturating_sub(out.len() + 1 + usize::from(late_n > 0));
    let mut cut_off = None;
    if body.len() > room {
        let left = body.split_off(room.saturating_sub(1));
        cut_off = Some(format!("not listed, over {LINES_MAX} lines: {} moved", left.len()));
    }
    out.extend(body.into_iter().map(|(.., line)| line).chain(cut_off));
    if late_n > 0 {
        let more = if late_n > LATE_MAX { format!(", +{} more", late_n - LATE_MAX) } else { String::new() };
        let named: Vec<String> = late.into_iter().take(LATE_MAX).map(|(_, name)| name).collect();
        out.push(format!("past their date, nothing new: {}{more}", named.join(", ")));
    }
    if quiet_n > 0 {
        let kinds = quiet.iter().map(|(kind, n)| format!("{n} {kind}")).collect::<Vec<_>>().join(", ");
        out.push(format!("quiet, not listed: {kinds}"));
    }
    out
}

/// The instant a row's close stands at: a routed row's `closed_at`/`last_updated` ([`crate::legacy::ended`]), else the
/// native record's ([`crate::duetruth::closed_at`]).
fn ended_at(row: &Row) -> Option<f64> {
    crate::legacy::ended(row).or_else(|| crate::duetruth::closed_at(row))
}

/// The ids of the closed rows of `rows` that live in one record (`native`), for the rehydration batch.
fn slim_ids<'a>(rows: &[(&'a Row, bool)], native: bool) -> Vec<&'a str> {
    rows.iter().filter(|(row, n)| *n == native && closed(row)).map(|(row, _)| s(row, "id")).collect()
}

/// The newest instant `seat` wrote on `row` — a comment of its own, an observation it left, a close it stamped — read
/// from the stamps the row carries (the native record's `at`, a routed ledger's `ts`), or None when it wrote nothing on
/// it that carries a time. The routed union folds no history, so this is what either record can say of a write.
fn seat_last_write(row: &Row, seats: &fleetd_seats::record::SameSeats, seat: &str) -> Option<f64> {
    let mut newest: Option<f64> = None;
    let mut note = |by: &str, at: Option<f64>| {
        if seats.same(by, seat) {
            if let Some(at) = at {
                newest = Some(newest.map_or(at, |had: f64| had.max(at)));
            }
        }
    };
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        note(comment.get("by").and_then(Value::as_str).unwrap_or_default(), comment.get("at").or_else(|| comment.get("ts")).and_then(Value::as_f64));
    }
    if let Some(seen) = row.get("observed") {
        note(seen.get("by").and_then(Value::as_str).unwrap_or_default(), seen.get("ts").and_then(Value::as_f64));
    }
    if let Some(closed) = row.get("closed") {
        note(closed.get("by").and_then(Value::as_str).unwrap_or_default(), closed.get("at").and_then(Value::as_f64));
    }
    newest
}

fn follows(row: &Row, record: &Record, native: bool, seats: &fleetd_seats::record::SameSeats, seat: &str, now: f64) -> bool {
    if native {
        let id = s(row, "id");
        if record.maker(id).is_some_and(|maker| seats.same(maker, seat)) {
            return true;
        }
    }
    seat_last_write(row, seats, seat).is_some_and(|at| now - at <= FOLLOW_WINDOW_S)
}

/// One row of `seat` as a thread.
fn row_thread(row: &Row, seat: &str, now: f64, followed: bool, seats: &fleetd_seats::record::SameSeats) -> Thread {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let number = |v: Option<&Value>| v.and_then(Value::as_f64);
    let mut events = Vec::new();
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let by = text(comment.get("by"));
        if seats.same(by.as_str(), seat) { continue; }
        // The native record stamps a comment `at`, a routed ledger `ts`.
        if let Some(at) = number(comment.get("at")).or_else(|| number(comment.get("ts"))) {
            events.push((at, format!("{by}: {}", text(comment.get("text")))));
        }
    }
    let mut landed = None;
    if let Some(seen) = row.get("observed") {
        let evidence = text(seen.get("evidence"));
        if seen.get("rank").and_then(Value::as_str) == Some("measured") {
            landed = if evidence.starts_with("[live ") { Some("live") } else if evidence.starts_with("trunk:") { Some("landed") } else { None };
        }
        if let Some(at) = number(seen.get("ts")) {
            let said = landed.and_then(|word| landing_words(word, &evidence));
            events.push((at, said.unwrap_or_else(|| format!("seen by {}: {evidence}", text(seen.get("by"))))));
        }
    }
    let ended = closed(row);
    if let Some(at) = ended_at(row).filter(|_| ended) {
        // The native record keeps who and why under `closed`, a routed ledger in `closed_by` and `closed_reason`.
        let said = |native: &str, routed: &str| text(row.get("closed").and_then(|c| c.get(native)).or_else(|| row.get(routed)));
        let (by, why) = (said("by", "closed_by"), said("why", "closed_reason"));
        let by = if by.is_empty() { by } else { format!(" by {by}") };
        let why = if why.is_empty() { why } else { format!(": {why}") };
        events.push((at, format!("closed{by}{why}")));
    }
    if let Some(at) = number(row.get("created")).or_else(|| crate::legacy::filed(row)) {
        events.push((at, format!("new row: {}", s(row, "title"))));
    }
    let waits = s(row, "waits_for");
    let raw_state = match s(row, "state") { "" => s(row, "status"), st => st };
    let state = if ended { "closed" } else if let Some(word) = landed { word } else if !waits.is_empty() { "waiting" } else { raw_state };
    // A row that waits for a day ahead, or for something not there yet, is not late, whatever its old due says.
    let waiting = crate::resident::offer::is_waiting(row, now).is_some();
    let late = crate::paused::held_until(row).filter(|at| !ended && !waiting && *at < now).map(|at| {
        let clock = if number(row.get("due")).is_some() { "due" } else { "recheck due" };
        format!("{clock} {} ago", age(now - at))
    });
    let next = if ended && followed {
        format!("{}: closed, nothing next", s(row, "owner"))
    } else if ended {
        "nobody".to_owned()
    } else if !waits.is_empty() {
        format!("waits: {waits}")
    } else if followed {
        format!("{}: {}", s(row, "owner"), s(row, "next"))
    } else {
        format!("me: {}", s(row, "next"))
    };
    // A followed row never reads past its date: it is somebody else's clock, and this page shows only what moved.
    let late = if followed { None } else { late };
    let kind = if followed { ROWS_FOLLOWED } else { "rows" };
    Thread { kind, name: s(row, "id").to_owned(), state: state.to_owned(), events, late, next }
}

/// One ask the seat sent: one line, naming who it still waits on and then who answered.
fn ask_thread(ask: fleetd_chat::pending::SentAsk, now: f64) -> Thread {
    let answered = ask.answered.iter().map(|(who, ..)| who.as_str()).collect::<Vec<_>>().join(", ");
    let (done, of) = (ask.answered.len(), ask.answered.len() + ask.waiting.len());
    let words = if ask.text.is_empty() { String::new() } else { format!("; asked: {}", cut(&ask.text, 60)) };
    let (state, next) = if ask.waiting.is_empty() {
        ("answered".to_owned(), format!("me: check the evidence; answered {answered}{words}"))
    } else {
        let state = if done == 0 { "unanswered".to_owned() } else { format!("{done} of {of} answered") };
        let answered = if done == 0 { "nobody".to_owned() } else { answered };
        (state, format!("waiting on {}; answered {answered}{words}", ask.waiting.join(", ")))
    };
    Thread {
        kind: ASKS_SENT,
        name: format!("chat {}", ask.id.chars().take(8).collect::<String>()),
        state,
        late: ask.late.then(|| ask.at.map_or_else(|| "no answer".to_owned(), |at| format!("no answer in {}", age(now - at as f64)))),
        events: ask.answered.into_iter().filter_map(|(who, at, said)| Some((at? as f64, format!("{who}: {said}")))).collect(),
        next,
    }
}

/// What the seat owes and is owed in chat: the two halves `fleet chat pending` prints. False when a half did not read.
fn chat_threads(t: &Tasks, seat: &str, now: f64, threads: &mut Vec<Thread>, unknown: &mut Vec<String>) -> bool {
    if t.custody_domain().is_none() {
        unknown.push("chat (no chat store is bound to this front)".into());
        return false;
    }
    let store = t.chat_store();
    let settings = fleetd_chat::settings::Settings::new(t.root());
    let pending = fleetd_chat::pending::Pending { store: &store, settings: &settings };
    let name = |id: &str| format!("chat {}", id.chars().take(8).collect::<String>());
    let mut whole = true;
    match pending.comms_owed_rows(seat) {
        Ok((_, rows, _)) => threads.extend(rows.into_iter().map(|r| {
            let at = r.at.map(|at| at as f64);
            Thread {
                kind: "asks I owe",
                name: name(&r.id),
                state: "owed".into(),
                events: at.map(|at| (at, format!("{} asked: {}", r.from, r.text.as_deref().unwrap_or("(text not loaded)")))).into_iter().collect(),
                late: at.filter(|at| now - at >= ASK_LATE_S).map(|at| format!("asked {} ago", age(now - at))),
                next: format!("me: fleet chat ack {} done", r.id),
            }
        })),
        Err(why) => {
            unknown.push(format!("what I owe in chat ({why})"));
            whole = false;
        }
    }
    let (asks, faults) = pending.sent_asks(seat, now);
    if let Some(first) = faults.first() {
        unknown.push(format!("what others owe me in chat ({} {} {}, {} faults)", first.kind, first.r#where, first.reason, faults.len()));
        whole = false;
    }
    threads.extend(asks.into_iter().map(|ask| ask_thread(ask, now)));
    whole
}

/// Its running helpers and its session timers, as the seat duty reads them.
fn own_threads(t: &Tasks, seat: &str, now: f64, threads: &mut Vec<Thread>, unknown: &mut Vec<String>) {
    let Some(read) = &t.own_reads else {
        unknown.push("helpers and timers (no reader of the seat's own is bound to this front)".into());
        return;
    };
    let own = read(seat);
    match own.helpers {
        Ok(rows) => threads.extend(rows.iter().map(|row| {
            let word = |k: &str| row[k].as_str().unwrap_or_default();
            let label = if word("label").is_empty() || word("label") == "started by fleet" { word("id") } else { word("label") };
            let state = if word("state").is_empty() { "running" } else { word("state") };
            let act = if word("act").is_empty() { "worked" } else { word("act") };
            Thread {
                kind: "helpers",
                name: format!("helper {label}"),
                state: state.to_owned(),
                events: row["age_s"].as_f64().map(|ago| (now - ago, act.to_owned())).into_iter().collect(),
                late: None,
                next: "the helper".into(),
            }
        })),
        Err(why) => unknown.push(format!("helpers ({why})")),
    }
    match own.timers {
        Ok(timers) => {
            if !timers.covered {
                unknown.push("older timers (the transcript tail read may not show them all; check CronList)".into());
            }
            threads.extend(timers.armed.into_iter().map(|(timer, next)| Thread {
                kind: "timers",
                name: format!("timer {}", cut(&timer.prompt, 32)),
                state: if timer.missed { "missed" } else { "armed" }.into(),
                events: Vec::new(),
                late: timer.missed.then(|| "its time passed unfired".to_owned()),
                next: match next {
                    Some(next) => format!("me: fires in {}", age(next as f64 - now)),
                    None => format!("me: arm it again ({})", timer.cron),
                },
            }));
        }
        Err(why) => unknown.push(format!("timers ({why})")),
    }
}

/// The open rows `seat` owns, and those that closed after `since`: the rows `fab task list --mine` picks.
fn row_threads(t: &Tasks, seat: &str, since: f64, now: f64) -> Result<Vec<Thread>, String> {
    let union = crate::settings::Settings::load(t.root()).and_then(|st| t.union_rows(&st));
    let fold = union.map_err(|why| format!("the canonical task fold: {why}"))?;
    let front = t.root().join("fleetd-front");
    let seats = fleetd_seats::record::SameSeats::new(t.root(), &front);
    t.with_record(|record| {
        record.refresh()?;
        // Own rows: the ones `fab task list --mine` shows. Followed rows are somebody else's that moved since `since`
        // and that the seat follows. One listing, split by the seat's own name: a second listing would read the whole
        // fold twice for a page that shows at most [`LINES_MAX`] lines.
        let live = |row: &Row| !closed(row) || ended_at(row).is_some_and(|at| at > since);
        let mut own: Vec<(&Row, bool)> = Vec::new();
        let mut followed: Vec<(&Row, bool)> = Vec::new();
        for (row, native) in crate::verbs::listed(record, &fold, true, |_| true) {
            if crate::legacy::continued(row) && !native {
                continue;
            }
            if !live(row) {
                continue;
            }
            if seats.same(s(row, "owner"), seat) {
                own.push((row, native));
            } else {
                followed.push((row, native));
            }
        }
        // Memory keeps a closed row slim in both records: it is read whole off its ledger line.
        let (native, routed) = (slim_ids(&own, true).into_iter().chain(slim_ids(&followed, true)).collect::<Vec<_>>(), slim_ids(&own, false).into_iter().chain(slim_ids(&followed, false)).collect::<Vec<_>>());
        let mut whole = std::collections::BTreeMap::new();
        for (ids, rows) in [(&native, record.full_batch(&native)?), (&routed, fold.full_batch(&routed)?)] {
            whole.extend(ids.iter().copied().zip(rows).filter_map(|(id, row)| Some((id, row?))));
        }
        let mut threads = own.iter().map(|(row, _)| row_thread(whole.get(s(row, "id")).unwrap_or(row), seat, now, false, &seats)).collect::<Vec<_>>();
        threads.extend(followed.iter().filter_map(|(row, native)| {
            let row = whole.get(s(row, "id")).unwrap_or(row);
            follows(row, record, *native, &seats, seat, now).then(|| row_thread(row, seat, now, true, &seats))
        }));
        Ok(threads)
    })
}

/// Where the instant of `seat`'s last look stands: in its own folder.
fn stamp_path(t: &Tasks, seat: &str) -> Result<std::path::PathBuf, String> {
    let dir = fleetd_seats::record::seat_dir(&t.root().join("seats"), seat).map_err(|why| why.to_string())?;
    Ok(dir.join("last-look"))
}

/// The instant of the last look; None when the seat never looked.
fn last_look(t: &Tasks, seat: &str) -> Result<Option<f64>, String> {
    let path = stamp_path(t, seat)?;
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => std::str::from_utf8(&bytes).map_or(None, |text| text.trim().parse::<f64>().ok()).filter(|at| at.is_finite() && *at > 0.0).map(Some)
            .ok_or_else(|| format!("{} holds no time", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

/// `fab task list --mine --moved [--since T]`. A helper (`helper`) reads its parent's page and moves no last look, nor
/// does `--since`, nor a look whose rows or chat did not read: the next one shows that stretch again.
pub(crate) fn command(t: &Tasks, args: &[String], caller: &Caller, helper: bool) -> Say {
    let mut say = Say::default();
    let (fields, rest): (Map<String, Value>, Vec<String>) = match argv::take(args, &argv::TASK_FLAGS) {
        Ok(taken) => taken,
        Err(why) => return say.fail(2, &format!("fab task list: {why}\n{USAGE}")),
    };
    if !rest.is_empty() || fields.keys().any(|k| !["mine", "moved", "since"].contains(&k.as_str())) {
        return say.fail(2, &format!("fab task list --moved reads your own threads and takes --since only\n{USAGE}"));
    }
    if !fields.contains_key("mine") {
        return say.fail(2, USAGE);
    }
    let Some(raw_seat) = caller.name else {
        return say.fail(2, "fab task list --mine --moved: no seat key was proved on this call, so there is no 'mine'");
    };
    let resolved_seat = fleetd_seats::record::current_name(t.root(), &t.root().join("fleetd-front"), raw_seat.to_owned());
    let seat = resolved_seat.as_str();
    let now = crate::clock::now();
    let mut unknown = Vec::new();
    let mut note = "";
    let since = match flag(&fields, "since") {
        Some(spec) => match fleetd_chat::search::search_until_epoch(spec, now as i64) {
            Some(at) => at as f64,
            None => return say.fail(2, &format!("fab task list --moved: --since takes 30m, 2h, 1d or an ISO UTC time, not {spec}\n{USAGE}")),
        },
        None => match last_look(t, seat) {
            Ok(Some(at)) => at,
            Ok(None) => {
                note = ", first look, so the last 24h";
                now - FIRST_LOOK_S
            }
            Err(why) => {
                unknown.push(format!("the last look, so the last 24h ({why})"));
                now - FIRST_LOOK_S
            }
        },
    };
    let mut threads = Vec::new();
    let mut whole = match row_threads(t, seat, since, now) {
        Ok(rows) => {
            threads.extend(rows);
            true
        }
        Err(why) => {
            unknown.push(format!("rows ({why})"));
            false
        }
    };
    whole &= chat_threads(t, seat, now, &mut threads, &mut unknown);
    own_threads(t, seat, now, &mut threads, &mut unknown);
    let moves = !helper && !fields.contains_key("since");
    if moves && whole {
        let written = stamp_path(t, seat).and_then(|path| {
            path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|err| format!("{}: {err}", path.display()))?;
            fleetd_infra::fs::replace_atomic(&path, format!("{now:.3}\n").as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
                .map_err(|err| format!("{}: {err:?}", path.display()))
        });
        if let Err(why) = written {
            unknown.push(format!("this look was not kept, so the next shows it again ({why})"));
        }
    } else if moves {
        unknown.push("the last look is not moved, so the next look shows this stretch again".into());
    }
    let head = format!("since {} ({} ago{note})", fleetd_seats::record::epoch_ts(since).unwrap_or_else(|| since.to_string()), age(now - since));
    for line in words(&head, since, now, &threads, &unknown) {
        say.out(&line);
    }
    say
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(name: &str, events: &[(f64, &str)], late: Option<&str>) -> Thread {
        Thread { kind: "rows", name: name.into(), state: "open".into(), events: events.iter().map(|(at, w)| (*at, (*w).to_owned())).collect(), late: late.map(str::to_owned), next: "me".into() }
    }

    #[test]
    fn only_what_happened_after_the_last_look_moves_a_thread() {
        let threads = [
            thread("task/1", &[(50.0, "old"), (150.0, "new word"), (120.0, "older word")], None),
            thread("task/2", &[(100.0, "at the look itself")], None),
            thread("task/3", &[(40.0, "old")], Some("due 1m ago")),
            thread("task/4", &[(180.0, "newest")], None),
        ];
        let said = words("since then", 100.0, 200.0, &threads, &[]);
        assert_eq!(said, vec![
            "since then: 2 moved, 1 more past their date, 1 quiet".to_owned(),
            "task/4 | open | 20s ago newest | me".to_owned(),
            "task/1 | open | 50s ago new word (+1 more) | me".to_owned(),
            "past their date, nothing new: task/3 (due 1m ago)".to_owned(),
            "quiet, not listed: 1 rows".to_owned(),
        ]);
    }

    #[test]
    fn a_landing_says_what_landed() {
        let line = "[live 88a8244aee] trunk: commit 88a8244aee20e8d59e89e0053c56fd99ed455604 reached origin/main and its message names task/9: fix(x): cured (task/9)";
        assert_eq!(landing_words("live", line).as_deref(), Some("live 88a8244aee20: fix(x): cured (task/9)"));
        assert_eq!(landing_words("landed", "trunk: commit 88a8244aee20 reached origin/main and its message names task/9"), None);
    }

    #[test]
    fn a_long_page_is_cut_to_its_bound_and_keeps_what_did_not_read() {
        let threads: Vec<Thread> = (0..80).map(|n| thread(&format!("task/{n}"), &[(150.0, "new")], None)).collect();
        let said = words("h", 100.0, 200.0, &threads, &["chat (no store)".to_owned()]);
        assert_eq!(said.len(), LINES_MAX - 1, "{said:?}");
        assert_eq!(said[1], "UNKNOWN: chat (no store)");
        assert_eq!(said.last().map(String::as_str), Some("not listed, over 60 lines: 24 moved"));
    }

    #[test]
    fn same_second_chat_event_is_not_dropped_by_fractional_since() {
        let threads = [
            Thread { kind: "asks I owe", name: "chat same-in".into(), state: "owed".into(), events: vec![(1_700_000_100.0, "alice asked: check".into())], late: None, next: "me".into() },
            Thread { kind: ASKS_SENT, name: "chat same-ans".into(), state: "answered".into(), events: vec![(1_700_000_100.0, "bob closed my ask: done".into())], late: None, next: "me".into() },
            Thread { kind: "asks I owe", name: "chat prior-in".into(), state: "owed".into(), events: vec![(1_700_000_099.0, "alice asked: old".into())], late: None, next: "me".into() },
            thread("task/pre", &[(1_700_000_100.2, "before look")], None),
            thread("task/post", &[(1_700_000_100.7, "after look")], None),
        ];
        let said = words("since then", 1_700_000_100.456, 1_700_000_110.2, &threads, &[]);
        assert_eq!(said[0], "since then: 3 moved, 0 more past their date, 2 quiet", "{said:?}");
        assert!(said.iter().any(|l| l.starts_with("chat same-in |")), "same-second inbound chat dropped: {said:?}");
        assert!(said.iter().any(|l| l.starts_with("chat same-ans |")), "same-second answer chat dropped: {said:?}");
        assert!(said.iter().any(|l| l.starts_with("task/post |")), "post-look task row missing: {said:?}");
        assert!(!said.iter().any(|l| l.starts_with("chat prior-in |")), "earlier-second chat should be quiet: {said:?}");
        assert!(!said.iter().any(|l| l.starts_with("task/pre |")), "pre-look task row should be quiet: {said:?}");
    }

    #[test]
    fn a_followed_row_of_another_owner_shows_on_mine_moved() {
        let root = std::env::temp_dir().join(format!("g5-moved-followed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats/other-seat")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::json!({"tasks.fab_home": root.join("fab")}).to_string(),
        ).unwrap();
        let now = crate::clock::now();
        // Somebody else's row, filed by them, that I commented on yesterday and they moved today.
        let row = serde_json::json!({
            "id": "task/100", "kind": "task", "ev": "add", "state": "open", "priority": "P1",
            "title": "other owner row", "owner": "other-seat", "by": "other-seat", "project": "proj",
            "at": now - 10.0, "created": now - 86_400.0, "touched": now - 10.0, "due": now + 3600.0, "next": "finish it",
            "comments": [
                {"by": "me-seat", "text": "my word yesterday", "at": now - 86_400.0},
                {"by": "other-seat", "text": "theirs today", "at": now - 10.0},
            ],
        });
        let settings = crate::settings::Settings::load(&root).unwrap();
        crate::record::Record::open(&root, settings)
            .unwrap()
            .locked(|r| r.publish(row.as_object().unwrap().clone(), crate::record::Expect::Absent))
            .unwrap();
        let tasks = Tasks::open(&root);
        let caller = Caller { principal_id: "me-seat", name: Some("me-seat"), project_id: None, session_id: None };
        let say = command(&tasks, &["--mine", "--moved", "--since", "1h"].map(String::from), &caller, true);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let page = say.stdout();
        assert!(page.contains("task/100"), "followed row missing from the page: {page}");
        assert!(page.contains("other-seat:"), "followed row does not name its owner: {page}");
        assert!(!page.contains("me: finish it"), "followed row still says me: {page}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_closed_followed_row_names_its_owner() {
        let nowhere = std::path::Path::new("/nonexistent");
        let seats = fleetd_seats::record::SameSeats::new(nowhere, nowhere);
        let row = serde_json::json!({"id": "task/101", "state": "done", "owner": "other-seat",
            "closed": {"by": "other-seat", "why": "done", "at": 100.0}});
        let thread = row_thread(row.as_object().unwrap(), "me-seat", 200.0, true, &seats);
        assert_eq!(thread.next, "other-seat: closed, nothing next");
    }

    #[test]
    fn a_followed_rows_own_word_under_an_old_name_is_no_movement() {
        let root = std::env::temp_dir().join(format!("g5-moved-followed-old-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats/other-seat")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(
            root.join(".state/actors.json"),
            r#"{"by_name":{"me-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        ).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::json!({"tasks.fab_home": root.join("fab")}).to_string(),
        ).unwrap();
        let now = crate::clock::now();
        // Somebody else's row: my word on it under the name I carried then, and their word today.
        let row = serde_json::json!({
            "id": "task/101", "kind": "task", "ev": "add", "state": "open", "priority": "P1",
            "title": "followed, old name", "owner": "other-seat", "by": "other-seat", "project": "proj",
            "at": now - 10.0, "created": now - 86_400.0, "touched": now - 10.0, "due": now + 3600.0, "next": "finish it",
            "comments": [
                {"by": "me-seat", "text": "my word under my old name", "at": now - 5.0},
                {"by": "other-seat", "text": "theirs today", "at": now - 10.0},
            ],
        });
        let settings = crate::settings::Settings::load(&root).unwrap();
        crate::record::Record::open(&root, settings)
            .unwrap()
            .locked(|r| r.publish(row.as_object().unwrap().clone(), crate::record::Expect::Absent))
            .unwrap();
        let tasks = Tasks::open(&root);
        let caller = Caller { principal_id: "new-seat", name: Some("new-seat"), project_id: None, session_id: None };
        let say = command(&tasks, &["--mine", "--moved", "--since", "1h"].map(String::from), &caller, true);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let page = say.stdout();
        assert!(page.contains("task/101"), "followed row missing from the page: {page}");
        assert!(page.contains("other-seat: theirs today"), "the other seat's word is missing: {page}");
        assert!(!page.contains("me-seat"), "my own word under my old name read as movement: {page}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_followed_row_stands_below_every_other_thread() {
        let at = |second: f64, what: &str| vec![(second, what.to_owned())];
        let kind = |name: &str, kind_name: &'static str| Thread {
            kind: kind_name, name: name.into(), state: "open".into(), events: at(150.0, "new word"), late: None, next: "me".into(),
        };
        let threads = [
            kind("task/1", "rows"),
            kind("chat owed", "asks I owe"),
            kind("helper 1", "helpers"),
            kind("timer 1", "timers"),
            kind("chat sent", ASKS_SENT),
            kind("task/9", ROWS_FOLLOWED),
        ];
        let said = words("since then", 100.0, 200.0, &threads, &[]);
        assert_eq!(said.last().map(String::as_str), Some("task/9 | open | 50s ago new word | me"), "{said:?}");
        assert_eq!(&said[1..said.len() - 1], ["task/1 | open | 50s ago new word | me", "chat owed | open | 50s ago new word | me", "helper 1 | open | 50s ago new word | me", "timer 1 | open | 50s ago new word | me", "chat sent | open | 50s ago new word | me"], "{said:?}");
    }

    #[test]
    fn a_stale_or_quiet_followed_row_is_not_listed() {
        let root = std::env::temp_dir().join(format!("g5-moved-followed-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats/other-seat")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::json!({"tasks.fab_home": root.join("fab")}).to_string(),
        ).unwrap();
        let now = crate::clock::now();
        // My comment on it is five days old: past the window, so I do not follow it.
        let stale = serde_json::json!({
            "id": "task/200", "kind": "task", "ev": "add", "state": "open", "priority": "P1",
            "title": "stale followed", "owner": "other-seat", "by": "other-seat", "project": "proj",
            "at": now - 10.0, "created": now - 86_400.0, "touched": now - 10.0, "due": now + 3600.0, "next": "finish it",
            "comments": [{"by": "me-seat", "text": "my word five days ago", "at": now - 432_000.0}],
        });
        // I filed it, so I follow it; nothing moved since the last look, so it is quiet.
        let quiet = serde_json::json!({
            "id": "task/300", "kind": "task", "ev": "add", "state": "open", "priority": "P1",
            "title": "quiet followed", "owner": "other-seat", "by": "me-seat", "project": "proj",
            "at": now - 10_000.0, "created": now - 86_400.0, "touched": now - 10_000.0, "due": now + 3600.0, "next": "wait",
        });
        let settings = crate::settings::Settings::load(&root).unwrap();
        let mut record = crate::record::Record::open(&root, settings).unwrap();
        record
            .locked(|r| r.publish(stale.as_object().unwrap().clone(), crate::record::Expect::Absent))
            .unwrap();
        record
            .locked(|r| r.publish(quiet.as_object().unwrap().clone(), crate::record::Expect::Absent))
            .unwrap();
        let tasks = Tasks::open(&root);
        let caller = Caller { principal_id: "me-seat", name: Some("me-seat"), project_id: None, session_id: None };
        let say = command(&tasks, &["--mine", "--moved", "--since", "1h"].map(String::from), &caller, true);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let page = say.stdout();
        assert!(!page.contains("task/200"), "a row whose own comment is past the window is still shown: {page}");
        assert!(!page.contains("task/300 |"), "a quiet followed row was listed, not counted: {page}");
        assert!(page.contains("1 rows I follow"), "the quiet followed row was not counted: {page}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn renamed_agent_sees_its_rows_with_mine_moved() {
        let root = std::env::temp_dir().join(format!("g5-moved-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(root.join("seats/new-seat")).unwrap();
        std::fs::write(
            root.join(".state/actors.json"),
            r#"{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        ).unwrap();
        let now = crate::clock::now();
        let row = serde_json::json!({
            "id": "task/55", "kind": "task", "ev": "add", "state": "open", "priority": "P1",
            "title": "old owner row", "owner": "old-seat", "by": "lead", "project": "proj",
            "at": now - 10.0, "created": now - 60.0, "touched": now - 10.0, "due": now + 3600.0, "next": "finish",
        });
        let settings = crate::settings::Settings::load(&root).unwrap();
        crate::record::Record::open(&root, settings)
            .unwrap()
            .locked(|r| r.publish(row.as_object().unwrap().clone(), crate::record::Expect::Absent))
            .unwrap();
        let tasks = Tasks::open(&root);
        let caller = Caller { principal_id: "new-seat", name: Some("new-seat"), project_id: None, session_id: None };
        let args = ["--mine", "--moved", "--since", "1h"].map(String::from);
        let say = command(&tasks, &args, &caller, true);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert!(say.stdout().contains("task/55"), "renamed agent missed row owned under old-seat: {}", say.stdout());
        let _ = std::fs::remove_dir_all(&root);
    }
}
