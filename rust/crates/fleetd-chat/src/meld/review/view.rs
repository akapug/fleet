use super::*;
use crate::meld::door;
use crate::render::launder;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_seats::{duty::SeatReading, SeatsDuty};

fn field<'a>(reading: &'a SeatReading, name: &str) -> Option<&'a str> {
    reading.read.as_ref().ok()?.0.get(name)?.as_str().filter(|s| !s.is_empty())
}

/// The project a seat's one readable record names.
fn team_of<'a>(readings: &'a [SeatReading], seat: &str) -> Result<Option<&'a str>, String> {
    let mut matches = readings.iter().filter(|r| key(&r.seat).as_deref() == Some(seat));
    let record = matches.next();
    if matches.next().is_some() || record.is_some_and(|r| r.read.is_err()) {
        return Err(format!("the seat record of {seat} is ambiguous or unreadable"));
    }
    Ok(record.and_then(|r| field(r, "project")))
}

/// A row wins over the named meld's convener or the bare tip's recent conveners. The callback returns only
/// owned evidence, so neither a room lookup nor an availability read can run with the dispatch book locked.
fn snapshot(mut bench: Bench<'_>, asked: &str, readings: &[SeatReading], read: &ReadRows, holds: &Holds) -> Result<(Context, String), String> {
    let meld = if asked.starts_with("meld-") {
        Some(door::review_of(bench.store, asked).map_err(|_| "the review meld is unreadable")?.ok_or_else(||
            format!("meld {asked} names no review tip: ask with the commit itself, `--for SHA` (the full 40-hex)"))?)
    } else { None };
    let tip = meld.as_ref().map(|(_, tip)| tip.as_str()).or_else(||
        (asked.len() == 40 && fleetd_infra::notary_receipt::is_sha(asked)).then_some(asked));
    let evidence = read(&|rows, held| dispatch::select(rows, held, asked, tip))
        .map_err(|_| "the review rows are unreadable: `fab dispatch list` says why")??;
    let (id, author, source, contributors) = if let Some(row) = evidence.row {
        let mut people = row.contributors;
        if let Some((convener, _)) = &meld {
            let k = key(convener).ok_or("review convener is unknown")?;
            if let Some(known) = &mut people { known.insert(k); }
        }
        (row.id, row.author, "row".to_owned(), people)
    } else {
        let tip = tip.ok_or("the review row is unknown")?;
        let (author, source) = if let Some((convener, _)) = &meld {
            (convener.clone(), format!("meld {asked}"))
        } else {
            let authors = door::conveners_of_tip(bench.store, bench.settings, tip).map_err(|_| "the review melds are unreadable")?;
            if authors.len() > 1 { return Err(format!("{} review melds with different conveners read {tip}", authors.len())); }
            match authors.into_iter().next() {
                Some(author) => (author, "meld".into()),
                None => (bench.asker.clone(), "asker".into()),
            }
        };
        let author = key(&author).ok_or("review author is unknown")?;
        (tip.to_owned(), author.clone(), source, Some(BTreeSet::from([author])))
    };
    // The bench is the caller's project: a change of another project, or of none, gets no seat offered for it.
    let caller = key(&bench.asker).ok_or("your seat name is unknown")?;
    let mine = team_of(readings, &caller)?.ok_or("your own seat record names no project")?;
    let theirs = team_of(readings, &author)?.ok_or_else(||
        format!("{id} is of no known project: the seat record of its author {author} names none"))?;
    if theirs != mine {
        return Err(format!("{id} is of project {theirs}, not yours ({mine})"));
    }
    // Nothing places this commit but its asker: only the project's own repository says it is theirs.
    if source == "asker" && !holds(mine, &id)? {
        return Err(format!("no repository of your project ({mine}) holds {id}, and no review row or meld names it"));
    }
    bench.asker = author;
    let family = readings.iter().find(|r| key(&r.seat).as_ref() == Some(&bench.asker)).and_then(|r| field(r, "family"));
    let loose = bench.loose();
    let mut available = BTreeMap::new();
    for r in readings {
        let Some(k) = key(&r.seat) else { continue };
        if !on_bench(Some(mine), field(r, "project"), loose) { continue; }
        let mut facts = r.read.as_ref().map(|(_, verdict, facts)| from_facts(facts, verdict)).unwrap_or_default();
        if evidence.held.contains(&k) { facts.busy = Some(true); }
        available.entry(k).and_modify(|v| *v = Availability::default()).or_insert(facts);
    }
    let mut context = bench.context(&id, family, available);
    context.contributors = contributors;
    if let Err(why) = &context.blocking { return Err(why.clone()); }
    Ok((context, source))
}

pub(crate) fn view(store: &ChatStore, settings: &Settings, duty: &SeatsDuty, call: &Call<'_>, asked: &str, json: bool, (read, holds): (&ReadRows, &Holds)) -> CliAnswer {
    let (Some(caller), Some(asker), Some(project_id)) = (call.caller, call.seat(), call.caller_text("project_id")) else {
        return CliAnswer::refuse(2, "fleet chat seats: review eligibility UNKNOWN: no signed seat project".into());
    };
    if call.roster.authorize(caller, "session.open").is_err() {
        return CliAnswer::refuse(2, "fleet chat seats: review eligibility UNKNOWN: the signed identity is not current".into());
    }
    let bench = Bench { store, settings, asker: asker.into(), project_id: Some(project_id.into()) };
    let Ok(readings) = duty.seat_reads() else {
        return CliAnswer::refuse(1, "fleet chat seats: review eligibility UNKNOWN: the register did not read".into());
    };
    let (context, source) = match snapshot(bench, asked, &readings, read, holds) {
        Ok(found) => found,
        // Nothing to judge a seat by: the reason once, never a row per seat.
        Err(why) => {
            let line = if json {
                json!({"for":asked, "author":null, "author_from":null, "seats":[], "outside_project":0,
                    "review_tree":null, "next":null, "blocking":null, "why":why}).to_string()
            } else {
                launder(&format!("review of {asked}: who can take it is UNKNOWN: {why}; a fresh-context reader (a subagent briefed with the diff alone) takes the read")).replace('\t', "")
            };
            return CliAnswer::out(0, vec![line]);
        }
    };
    let rows: Vec<Value> = readings.iter().filter(|r| key(&r.seat).is_some_and(|k| context.availability.contains_key(&k))).map(|r| {
            let family = field(r, "family");
            json!({"seat":r.seat, "family":family, "review":project(&r.seat, family, &context, asked)})
        }).collect();
    let outside = readings.len() - rows.len();
    let tree = duty.fold_setting("models.review_tree").and_then(|v| match v {
        Value::String(s) => serde_json::from_str::<Vec<String>>(&s).ok(),
        other => serde_json::from_value(other).ok(),
    }).filter(|t| !t.is_empty());
    let next = tree.as_ref().filter(|_| !rows.is_empty()).map(|t| pick(t, &rows));
    let blocks = context.blocking.as_ref().ok();
    if json {
        return CliAnswer::out(0, vec![json!({"for":asked, "author":context.author, "author_from":source,
            "seats":rows, "outside_project":outside, "review_tree":tree, "next":next, "blocking":blocks}).to_string()]);
    }
    let source = match source.as_str() {
        "asker" => " (you: no review row or meld names this tip yet)".into(),
        s => format!(" (from the {s})"),
    };
    let blocks = match blocks {
        Some(b) if !b.is_empty() => b.iter().cloned().collect::<Vec<_>>().join(", "),
        _ => "none".into(),
    };
    let author = context.author.as_deref().unwrap_or("UNKNOWN");
    let wide = rows.iter().filter_map(|r| r["seat"].as_str()).map(str::len).max().unwrap_or(0).max(4);
    let (mut can, mut later, mut cant, mut unknown) = (0, 0, 0, 0);
    // Who can take it first, then once free, then unknown; those who cannot, by reason, in a line each.
    let mut lines = vec![(0, String::new())];
    let mut refused: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for row in &rows {
        let seat = row["seat"].as_str().unwrap_or_default();
        let review = &row["review"];
        let reason = review["reason"].as_str().unwrap_or_default();
        let (rank, prefix) = match review["state"].as_str() {
            Some("eligible") if review["code"] == "busy" => { later += 1; (2, "") }
            Some("eligible") => { can += 1; (1, "") }
            Some("unavailable") => { cant += 1; refused.entry(reason).or_default().push(seat); continue }
            _ => { unknown += 1; (3, "UNKNOWN: ") }
        };
        lines.push((rank, format!("  {seat:<wide$}  {prefix}{reason}")));
    }
    lines.sort_by_key(|(rank, _)| *rank);
    let mut lines: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
    lines.extend(refused.iter().map(|(reason, seats)| format!("  {} can't: {reason}: {}", seats.len(), seats.join(", "))));
    lines[0] = format!("review of {asked} by {author}{source}: of {} seat(s), {can} can take it now, {later} once free (an invite queues), {cant} can't, {unknown} UNKNOWN; blocking reasons ({SETTING_BLOCKING}): {blocks}", rows.len());
    if outside > 0 { lines.push(format!("  ({outside} seat(s) outside this review's project not listed)")); }
    if can == 0 {
        let why = if unknown > 0 { format!("no seat is known to take it now ({unknown} UNKNOWN)") } else { format!("nobody {CAN_TAKE} now") };
        lines.push(format!("  {why}: a fresh-context reader (a subagent briefed with the diff alone) takes the read"));
    }
    // The tree names a seat, or what to do with nobody free: with one free it has nothing to add.
    if let Some(next) = next.filter(|n| can == 0 || n["seat"].is_string()) {
        let why = next["why"].as_str().unwrap_or_default();
        let line = match (next["rung"].as_str(), next["seat"].as_str()) {
            (Some(rung), Some(seat)) => format!("{rung} -> @{seat} ({why})"),
            _ => why.into(),
        };
        lines.push(format!("  next by models.review_tree: {line}"));
    }
    CliAnswer::out(0, lines.iter().map(|s| launder(s).replace('\t', "")).collect())
}

fn pick(tree: &[String], rows: &[Value]) -> Value {
    let mut skipped = Vec::new();
    for word in tree {
        let pick = |state: &str, seat: Option<&str>, why: &str| json!({"rung":word, "seat":seat, "state":state, "why":why, "skipped":skipped});
        match word.as_str() {
            "wait-for-reset" => return pick("wait", None, "every rung before wait-for-reset had no seat that can take it; wait for a reset"),
            "council" => return pick("council", None, "no seat before the council rung can take it; convene a council of fresh readers"),
            _ => {}
        }
        let mut names = Vec::new();
        for row in rows.iter().filter(|r| r["seat"] == word.as_str() || r["family"] == word.as_str()) {
            if row["review"]["state"] == "eligible" {
                return pick("seat", row["seat"].as_str(), row["review"]["reason"].as_str().unwrap_or(CAN_TAKE));
            }
            names.push(format!("@{}", row["seat"].as_str().unwrap_or_default()));
        }
        skipped.push(if names.is_empty() { format!("{word}: no seat by that name") }
            else { format!("{word}: no seat there can take it now ({})", names.join("; ")) });
    }
    json!({"rung":null, "seat":null, "state":"none", "why":"no rung names a seat that can take it and the tree has no wait-for-reset", "skipped":skipped})
}
