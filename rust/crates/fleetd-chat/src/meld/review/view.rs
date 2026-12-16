//! Gen3 seats/verbs.py `chat_seats`: one register walk, one projection per candidate, never the presence roster.
use super::*;
use crate::meld::door;
use crate::render::launder;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_seats::{duty::SeatReading, identity::store::shared::project_repos_ro, SeatsDuty};

fn field<'a>(reading: &'a SeatReading, name: &str) -> Option<&'a str> {
    reading.read.as_ref().ok()?.0.get(name)?.as_str().filter(|s| !s.is_empty())
}

/// A row wins over the named meld's convener or the bare tip's recent conveners. The callback returns only
/// owned evidence, so neither a room lookup nor an availability read can run with the dispatch book locked.
fn snapshot(mut bench: Bench<'_>, asked: &str, readings: &[SeatReading], read: &ReadRows) -> Result<(Context, String), String> {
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
    bench.asker = author;
    let mut matches = readings.iter().filter(|r| key(&r.seat).as_ref() == Some(&bench.asker));
    let record = matches.next();
    if matches.next().is_some() || record.is_some_and(|r| r.read.is_err()) {
        return Err("the review author's seat record is ambiguous or unreadable".into());
    }
    let team = record.and_then(|r| field(r, "project"));
    let loose = bench.loose();
    let mut available = BTreeMap::new();
    for r in readings {
        let Some(k) = key(&r.seat) else { continue };
        if !on_bench(team, field(r, "project"), loose) { continue; }
        let mut facts = r.read.as_ref().map(|(_, verdict, facts)| from_facts(facts, verdict)).unwrap_or_default();
        if evidence.held.contains(&k) { facts.busy = Some(true); }
        // Conflicting spellings prove nothing, just as ReviewContext.__post_init__ in gen3.
        available.entry(k).and_modify(|v| *v = Availability::default()).or_insert(facts);
    }
    let mut context = bench.context(&id, record.and_then(|r| field(r, "family")), available);
    context.contributors = contributors;
    if let Err(why) = &context.blocking { return Err(why.clone()); }
    Ok((context, source))
}

pub(crate) fn view(store: &ChatStore, settings: &Settings, duty: &SeatsDuty, call: &Call<'_>, asked: &str, json: bool, read: &ReadRows) -> CliAnswer {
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
    // The estate join is valid only for the caller's one signed project. No registry bindings are composed here.
    let estate = project_repos_ro(&store.global_dir).ok().flatten()
        .is_some_and(|rows| !rows.is_empty() && rows.iter().all(|(id, _)| id == project_id));
    let result = if estate { snapshot(bench, asked, &readings, read) }
        else { Err("the store does not prove a single signed project for this review".into()) };
    let (context, source) = match result {
        Ok((context, source)) => (context, Some(source)),
        Err(why) => (Context { row_id: asked.into(), project_id: None, author: None, author_family: None,
            contributors: None, availability: BTreeMap::new(), blocking: Err(why) }, None),
    };
    let rows: Vec<Value> = readings.iter().filter(|r| context.availability.is_empty()
        || key(&r.seat).is_some_and(|k| context.availability.contains_key(&k))).map(|r| {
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
    let source = match source.as_deref() {
        Some("asker") => " (you: no review row or meld names this tip yet)".into(),
        Some(s) => format!(" (from the {s})"),
        None => String::new(),
    };
    let blocks = match blocks {
        None => "UNKNOWN, no review context".into(),
        Some(b) if b.is_empty() => "none".into(),
        Some(b) => b.iter().cloned().collect::<Vec<_>>().join(", "),
    };
    let author = context.author.as_deref().unwrap_or("UNKNOWN");
    let wide = rows.iter().filter_map(|r| r["seat"].as_str()).map(str::len).max().unwrap_or(0).max(4);
    let (mut can, mut later, mut cant, mut unknown) = (0, 0, 0, 0);
    let mut lines = vec![String::new()];
    for row in &rows {
        let seat = row["seat"].as_str().unwrap_or_default();
        let review = &row["review"];
        let prefix = match review["state"].as_str() {
            Some("eligible") if review["code"] == "busy" => { later += 1; "" }
            Some("eligible") => { can += 1; "" }
            Some("unavailable") => { cant += 1; "can't: " }
            _ => { unknown += 1; "UNKNOWN: " }
        };
        lines.push(format!("  {seat:<wide$}  {prefix}{}", review["reason"].as_str().unwrap_or_default()));
    }
    lines[0] = format!("review of {asked} by {author}{source}: of {} seat(s), {can} can take it now, {later} once free (an invite queues), {cant} can't, {unknown} UNKNOWN; blocking reasons ({SETTING_BLOCKING}): {blocks}", rows.len());
    if outside > 0 { lines.push(format!("  ({outside} seat(s) outside this review's project not listed)")); }
    if can == 0 {
        let why = if unknown > 0 { format!("no seat is known to take it now ({unknown} UNKNOWN)") } else { format!("nobody {CAN_TAKE} now") };
        lines.push(format!("  {why}: a fresh-context reader (a subagent briefed with the diff alone) takes the read"));
    }
    if let Some(next) = next {
        let why = next["why"].as_str().unwrap_or_default();
        let line = match (next["rung"].as_str(), next["seat"].as_str()) {
            (Some(rung), Some(seat)) => format!("{rung} -> @{seat} ({why})"),
            _ => why.into(),
        };
        lines.push(format!("  next by models.review_tree: {line}"));
    }
    CliAnswer::out(0, lines.iter().map(|s| launder(s).replace('\t', "")).collect())
}

/// Gen3 models.pick: suggest from this snapshot only. Never grant a review or promote an unknown seat.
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
