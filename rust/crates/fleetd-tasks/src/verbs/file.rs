use super::read::{plain, tagged_project};
use super::{
    after, flag, field, now, s, Caller, Expect, Home, legacy, Map, Path, PRIORITIES, REFS_MAX, Record,
    Roster, Row, Say, Settings, Value, CRITERIA_MAX, iso, json, named_in_zone, parse_duration,
    parse_when_zone, repr, task_number, task_usage,
};

// ---- add ------------------------------------------------------------------------------------------------------

pub(crate) fn filed_by_seat(state: &Path, seat: &str) -> Option<String> {
    fleetd_seats::record::record_read(state, seat).ok().flatten()
        .and_then(|rec| rec.get("project").and_then(Value::as_str).map(str::to_owned))
        .filter(|p| !p.trim().is_empty())
}

fn filed_from(root: &Path, ours: &[String], cwd: Option<&str>) -> Result<Option<String>, String> {
    let Ok(projects) = crate::lanes::projects(root) else { return Ok(None) };
    let own = crate::update::OWN_PROJECT;
    let about = cwd.and_then(|cwd| fleetd_store::ProjectLens::new(root).project_for_cwd(cwd)).unwrap_or_else(|| own.to_owned());
    let about = if ours.contains(&about) { own.to_owned() } else { about };
    let folder = projects.get(&about).and_then(|p| p.get("path")).and_then(Value::as_str).filter(|f| !f.is_empty());
    match folder.filter(|f| Path::new(f).is_dir() && !Path::new(f).join(".git").exists()) {
        Some(folder) => Err(format!("this directory belongs to project {about}, whose folder {folder} holds other projects and is no git checkout, so it names no one project's work. Name the row's project: fab task add ... --project NAME (for example --project fleet)")),
        None => Ok(Some(about)),
    }
}

/// The project the registry gives `cwd`'s checkout when it is not the owner's `about`; fleet's own tags are one. None where
/// no checkout claims the folder: there is nothing to disagree with.
fn other_project(root: &Path, ours: &[String], cwd: Option<&str>, about: &str) -> Option<String> {
    let claimed = fleetd_store::ProjectLens::new(root).project_for_cwd(cwd?)?;
    let projects = crate::lanes::projects(root).ok()?;
    let folder = projects.get(&claimed)?.get("path")?.as_str()?;
    let group = |p: &str| if ours.iter().any(|o| o == p) { crate::update::OWN_PROJECT.to_owned() } else { p.to_owned() };
    (Path::new(folder).join(".git").exists() && group(&claimed) != group(about)).then_some(claimed)
}

#[allow(clippy::too_many_arguments)]
/// native-only: the due offer, from closes only the native record stamps
pub(crate) fn add(
    record: &mut Record, root: &Path, domain: Option<&crate::custodyserve::Domain>, mut say: Say, mut fields: Map<String, Value>, words: Vec<String>,
    caller: &Caller, roster: &dyn Roster, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, cwd: Option<&str>, helper: Option<&str>,
) -> Say {
    let Some(by) = caller.name else {
        return say.fail(2, "fab task add: author UNKNOWN — no seat key was proved on this call. Nothing was written");
    };
    let title = flag(&fields, "title").filter(|t| !t.is_empty()).map(str::to_owned).unwrap_or_else(|| words.join(" "));
    if title.is_empty() { return say.fail(2, &format!("fab task add: a task needs a title\n{}", task_usage())); }
    let asker = crate::fromoutside::asker(root, by, helper);
    let guest_who = asker.as_ref().filter(|a| !a.member).map(|a| a.who.as_str());
    fields.insert("title".into(), Value::from(crate::fromoutside::signed(&title, guest_who)));
    let mut folder_says = None;
    if let Some(project) = flag(&fields, "project").map(str::to_owned) {
        let project = match crate::update::moved_project(root, &project) {
            Ok(project) => project,
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        };
        fields.insert("about".into(), Value::from(project.as_str()));
        fields.insert("project".into(), Value::from(project));
    } else {
        let owner = flag(&fields, "owner").filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case("unowned")).unwrap_or(by);
        let about = match filed_by_seat(domain.map_or(root, |d| d.state_root.as_path()), owner) {
            Some(about) => {
                folder_says = other_project(root, &record.settings.ledger_seat_projects, cwd, &about);
                Some(about)
            }
            None => match filed_from(root, &record.settings.ledger_seat_projects, cwd) {
                Ok(about) => about,
                Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
            },
        };
        if let Some(about) = about {
            fields.insert("about".into(), Value::from(about.as_str()));
            fields.insert("project".into(), Value::from(about));
        }
    }
    let now = now();
    let authority = fleetd_seats::restlive::HomeAuthority {
        global: root.to_path_buf(),
        state_root: domain.map_or_else(|| root.to_path_buf(), |d| d.state_root.clone()),
        chat_dir: domain.map(|d| d.chat_dir.clone()),
        integrator_seat: record.settings.integrator_seat.clone(),
        owner_names: crate::owner::owner_names(&record.settings),
        now,
    };
    let marked = fleetd_infra::owner_wait::on_the_page(&fields);
    let card = fleetd_infra::owner_wait::card_answers_on(&fields, &fields);
    let judged = if marked {
        fleetd_infra::owner_wait::judge_card(&serde_json::Value::from(card.clone()))
    } else {
        Default::default()
    };
    if marked && !judged.enters() {
        return say.fail(2, &fleetd_infra::owner_wait::card_refusal("fab task add", &serde_json::Value::from(card), &judged));
    }
    let told = marked.then(|| fleetd_infra::owner_wait::card_note("fab task add", &judged))
        .flatten().map(|n| format!("  {n}")).unwrap_or_default();
    let (rec, near) = match admit_with_authority(record, "task", &card, by, now, roster, Some(&authority)) {
        Ok(rec) => rec,
        Err(e) => return say.fail(1, &format!("fab task add: {e}")),
    };
    let mut rec = rec;
    let words: Vec<&str> = card.get("after").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if !words.is_empty() {
        let routed = union.and_then(|u| u.as_ref().ok()).map(std::sync::Arc::as_ref);
        let row_of = |id: &str| after::row_in(record, routed, id);
        match after::asked(None, &words, &row_of, &|sha| after::full_sha(cwd, sha), root, cwd) {
            Ok((items, repo)) => {
                rec.insert("after".into(), Value::from(items));
                if let Some(repo) = repo { rec.insert("after_repo".into(), Value::from(repo)); }
            }
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        }
    }
    let held: Vec<&String> = match union {
        Some(Err(why)) => return say.fail(1, &format!("fab task add: the canonical task fold is UNKNOWN: {why}; a new task id cannot be minted on a guess. Re-read with `fleet q tasks`, or name the row's id explicitly")),
        Some(Ok(rows)) => rows.rows.keys().collect(),
        None => Vec::new(),
    };
    let past = held.into_iter().filter_map(|id| task_number(id)).max().unwrap_or(0);
    let hits = {
        let mut open: Vec<Row> = record.items(false).into_iter().cloned().collect();
        if let Some(Ok(fold)) = union {
            open.retain(|r| legacy::pick(Some(r), fold.get(s(r, "id"))) == Home::Native);
            open.extend(legacy::routed_open(fold, record).map(|(_, r)| (*r).clone()));
        }
        let others: Vec<&Row> = open.iter().collect();
        crate::brief::same_shape_hits(&rec, others, 3)
    };
    if let Some(asker) = &asker { crate::fromoutside::bear(&mut rec, asker); }
    if let Some(ids) = crate::brief::same_shape_ids(&hits) {
        rec.insert("same_shape".into(), Value::from(ids));
    }
    let written = record.locked(|r| {
        let top = r.ids().filter_map(|id| task_number(id)).max().unwrap_or(0).max(past);
        let mut row = rec;
        row.insert("id".into(), Value::from(format!("task/{}", top + 1)));
        stamp(&mut row, "add", by, Value::Null, now);
        r.publish(row, Expect::Absent)
    });
    match written {
        Err(e) => say.fail(1, &format!("fab task add: {e}")),
        Ok(row) => {
            say.out(&format!("{} add [{}]", s(&row, "id"), s(&row, "state")));
            if !told.is_empty() { say.out(&told); }
            if let Some(said) = &near { say.out(&format!("  {said}")); }
            let about = s(&row, "about");
            say.out(&format!("  about {}", if about.is_empty() { "UNKNOWN" } else { about }));
            if !about.is_empty() {
                say.out(&format!("  retag with fab task update {} --project NAME --because TEXT", s(&row, "id")));
            }
            if let Some(folder) = &folder_says {
                say.out(&format!("  this folder is project {folder}, the row's owner stands in {about}: the owner's is written"));
            }
            let git = crate::git::Git { timeout: record.settings.git_timeout };
            let checkouts: Vec<std::path::PathBuf> = crate::custodyserve::project_key(root, tagged_project(&row))
                .map(|project| crate::commitproof::project_checkouts(root, &project, &record.settings.union_fab_home))
                .unwrap_or_default();
            let brief_text = format!("{} {}", s(&row, "title"), s(&row, "next"));
            let places = crate::brief::cited_places(&brief_text);
            for line in crate::brief::verify_cited_places(&checkouts, &git, &places, &brief_text, "the row went in") {
                say.out(&format!("  {line}"));
            }
            for line in crate::brief::case_witness_notes(&brief_text) {
                say.out(&format!("  {line}"));
            }
            if let Some(note) = crate::handoff::whose_note(root, &authority.state_root, by, s(&row, "owner"), [&row]) {
                say.out(&format!("  {note}"));
            }
            let owner = s(&row, "owner");
            if !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") {
                say.gave = Some(Box::new((owner.to_owned(), s(&row, "id").to_owned())));
                let mut cache = crate::brief::PassCache::default();
                let family = cache.family(root, &authority.state_root, owner);
                let values = crate::resident::values_arc(root);
                let words = crate::brief::tier_brief_words(&values);
                let pol = crate::brief::policy_for_family(family.as_deref(), &words);
                if !matches!(pol, crate::brief::Policy::Off | crate::brief::Policy::None) {
                    let maker_family = cache.family(root, &authority.state_root, by);
                    let project_lead = tagged_project(&row).and_then(|p| {
                        let pop = crate::lanes::projects(root).ok()?;
                        let lead = crate::lanes::lead_of(root, p, &pop, &record.settings.lanes).ok()?;
                        Some(fleetd_seats::team::instead(root, p, lead, crate::clock::now()))
                    });
                    let owed = crate::brief::owed_by(Some(by), project_lead.as_deref(), maker_family.as_deref(), &words, owner);
                    if let Some(note) = crate::brief::handoff_note_with(
                        s(&row, "id"),
                        &row,
                        owner,
                        family.as_deref(),
                        &words,
                        &owed,
                        &mut |who| cache.family(root, &authority.state_root, who),
                    ) {
                        say.out(&format!("  {note}"));
                    }
                }
            }
            if let Some(offer) = crate::duetruth::offer(record.records(), s(&row, "owner"), 10) {
                let (n, median) = offer;
                let word = crate::duetruth::dur_word(median);
                say.out(&format!(
                    "  due offer: {}'s last {n} closed row{} took a median of {word}; --due {word} lands near it",
                    s(&row, "owner"),
                    if n == 1 { "" } else { "s" }
                ));
            }
            if let Some(hint) = crate::brief::red_first_hint(&row) {
                say.out(&format!("  {hint}"));
            }
            let mut why = (!has_done_criterion(&row)).then(|| "it does not say what done is".to_owned());
            if why.is_none() && row.get("refs").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                why = Some("it cites no path".to_owned());
            }
            if let Some(why) = why {
                let id = s(&row, "id");
                let owner = s(&row, "owner");
                let criterion = if has_done_criterion(&row) { "" } else { " --criterion TEXT" };
                // `update --ref` REPLACES the row's path refs (update.rs `ref_fields`), so a command printed with one
                // would drop the ones the row already holds. It is printed only where the row holds none.
                let held = row.get("refs").and_then(Value::as_array).into_iter().flatten()
                    .filter(|r| r.as_str().is_some_and(|t| matches!(crate::commitproof::classify_ref(t), Some(crate::commitproof::TaskRef::Path(_))))).count();
                let path = (held == 0).then(|| cited_paths(&Value::Object(row.clone()), &cited_suffixes(), 1)).and_then(|p| p.into_iter().next());
                let want = if held == 0 && path.is_none() { "; no path in its own words, so name one with --ref".to_owned() } else { String::new() };
                let anchor = path.map(|p| format!(" --ref {p}")).unwrap_or_default();
                say.out(&format!("  {why}{want}; to make it whole: fab task update {id}{criterion}{anchor} --because TEXT ({owner} runs it)"));
            }
            if let Some(note) = crate::brief::same_shape_note_from_hits(&hits) {
                for line in note.lines() {
                    say.out(&format!("  {line}"));
                }
                if let Some(target) = hits.iter().find(|(id, _, _, _)| id.starts_with("task/")).map(|(id, _, _, _)| id.as_str()) {
                    say.out(&format!(
                        "  if this row is one of them: fab task close {} 'duplicate-of {target}' — the record then says the drop came out of this look",
                        s(&row, "id")
                    ));
                }
            }
            let _ = &row; // row is already a Map<String, Value>
            let unstarted = crate::handoff::unstarted_note(root, &authority.state_root, &row, owner);
            let unstarted = unstarted.map(|note| format!("; {note}")).unwrap_or_default();
            say.out(&format!("filed: {}{unstarted}", s(&row, "id")));
            say
        }
    }
}

use crate::commitproof::cited_paths;
use crate::resident::offer::has_done_criterion;

fn cited_suffixes() -> Vec<String> {
    crate::commitproof::STALE_TARGET_SUFFIXES.iter().map(|w| (*w).to_owned()).collect()
}

fn parse_affects(words: &[Value]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        let raw = word.as_str().map_or_else(|| plain(word), str::to_owned);
        let name = raw.trim();
        if !fleetd_seats::restlive::valid_name(name) {
            return Err(format!("--affects {} is not a seat name (letters, digits, . _ -)", repr(name)));
        }
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    if out.len() > fleetd_seats::restlive::MAX {
        return Err(format!(
            "--affects names {} seats, the most a record holds is {}",
            out.len(),
            fleetd_seats::restlive::MAX
        ));
    }
    Ok(out)
}

pub(crate) fn admit(record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster) -> Result<Row, String> {
    Ok(admit_with_authority(record, kind, fields, by, now, roster, None)?.0)
}

fn act_stored(act: &str) -> String {
    let lines: Vec<&str> = act.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let labelled = |line: &str| crate::brief::brief_field(line).is_some();
    if lines.len() < 2 || !labelled(lines[0]) || !lines[1..].iter().any(|l| labelled(l)) {
        return crate::text::collapse(act);
    }
    let mut out = String::new();
    for line in lines {
        if !out.is_empty() {
            out.push_str(" / ");
        }
        out.push_str(line);
    }
    crate::text::collapse(&out)
}

pub(crate) fn guard_text_over_bound(fields: &Map<String, Value>) -> Result<(), String> {
    let max = crate::settings::FIELD_MAX;
    for key in ["title", "next", "criteria", "refs", "go_live_down", "about", "project"] {
        let Some(raw) = fields.get(key) else { continue };
        let words: Vec<&str> = match raw.as_array() {
            Some(items) => items.iter().filter_map(Value::as_str).collect(),
            None => vec![raw.as_str().unwrap_or("")],
        };
        let flag = match key { "title" => "--title", "next" => "--act", "criteria" => "--criterion", "refs" => "--ref", "go_live_down" => "--go-live-down", _ => key };
        let most = match key { "criteria" => CRITERIA_MAX, "refs" => REFS_MAX, _ => usize::MAX };
        if words.len() > most {
            return Err(format!("{flag} names {} entries, the most a record holds is {most}", words.len()));
        }
        for word in words {
            let measured = if key == "next" && word.contains('\n') { act_stored(word) } else { crate::text::collapse(word) };
            let n = measured.chars().count();
            if n > max {
                return Err(format!(
                    "{flag} carries {n} characters, over the {max}-character bound — the record cuts silently no more; put the long part in a comment (fab task comment task/N --stdin) and keep this field under {max}"
                ));
            }
        }
    }
    Ok(())
}

fn admit_with_authority(
    record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster,
    authority: Option<&dyn fleetd_seats::restlive::Authority>,
) -> Result<(Row, Option<String>), String> {
    guard_text_over_bound(fields)?;
    let title = field(flag(fields, "title").unwrap_or(""));
    let owner = field(flag(fields, "owner").filter(|o| !o.is_empty()).unwrap_or(by));
    let next = match flag(fields, "next") {
        Some(raw) if raw.contains('\n') => act_stored(raw),
        _ => field(flag(fields, "next").unwrap_or("")),
    };
    if title.is_empty() { return Err(format!("a {kind} needs a title")); }
    if kind == "task" && next.is_empty() { return Err("refused: a task needs its next act (--act TEXT)".into()); }
    let Clocks { due, recheck, near } = clock_of(record, fields, now)?;
    let check = crate::goals::check_of(&record.settings, fields, None)?;
    if check.is_some() && recheck.is_null() { return Err("a check reruns on --recheck DUR; give one".into()); }
    if let Some(p) = flag(fields, "priority") {
        if !PRIORITIES.contains(&p) {
            return Err(format!("--priority is one of {}", PRIORITIES.join(", ")));
        }
    }
    let intent = match flag(fields, "intent") {
        Some(word) => {
            let w = crate::text::collapse(word).to_lowercase();
            match fleetd_infra::intent::refused_choice(&w) {
                // The word a row may state is written as the stage it reads as, so a new row never carries the
                // old spelling; a row already on disk keeps whatever it holds and reads through `intent::read`.
                None => Value::from(fleetd_infra::intent::read(&w).expect("refused_choice took a word this reader knows")),
                Some(why) => return Err(why),
            }
        }
        None => Value::Null,
    };
    let affects = if let Some(raw) = fields.get("affects") {
        let words = raw.as_array().ok_or_else(|| "--affects must be a list of seat names".to_owned())?;
        let seats = parse_affects(words)?;
        if let Some(why) = fleetd_seats::restlive::admit(&seats, by, flag(fields, "go_live_down"), authority) {
            return Err(format!("refused: {why}"));
        }
        (!seats.is_empty()).then_some(seats)
    } else {
        if !flag(fields, "go_live_down").unwrap_or("").trim().is_empty() {
            return Err("--go-live-down names why the seats in --affects must be down; give --affects SEAT with it".into());
        }
        None
    };
    if owner.to_lowercase() != "unowned" {
        match roster.known(&owner) {
            None => return Err(format!("the seat roster is UNKNOWN, so owner {} can't be checked — nothing was recorded", repr(&owner))),
            Some(false) => return Err(format!("owner {} is not a seat on the roster — name the seat that holds this", repr(&owner))),
            Some(true) => {}
        }
    }
    let list = |key: &str| -> Value {
        Value::Array(fields.get(key).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(|w| Value::from(field(w))).collect())
    };
    let mut row = json!({
        "kind": kind, "title": title, "owner": owner, "next": next, "due": due, "recheck_s": recheck, "check": check,
        "criteria": list("criteria"), "refs": list("refs"), "state": "open", "rev": 1, "created": now,
        "touched": now, "round": null, "rounds": 0, "slowed": null, "told": null, "paged": null, "closed": null,
        "priority": fields.get("priority").cloned().unwrap_or(Value::Null),
    });
    if intent != Value::Null {
        row["intent"] = intent;
    }
    let waits = waits_for(fields);
    if !waits.is_empty() {
        row["waits_for"] = Value::from(waits);
    }
    if let Some(seats) = affects {
        row["affects"] = Value::Array(seats.into_iter().map(Value::from).collect());
        row["go_live_down"] = Value::from(field(flag(fields, "go_live_down").unwrap_or("")));
        row["affects_by"] = Value::from(field(by));
    }
    for key in ["about", "project"] {
        if let Some(val) = flag(fields, key) { row[key] = Value::from(field(val)); }
    }
    if let Some(look) = flag(fields, "look") {
        let look = look.trim();
        let must = flag(fields, "look_must").unwrap_or("").trim();
        crate::resident::lookrun::check_at_write(look, must)?;
        row["look"] = Value::from(look);
        row["look_must"] = Value::from(must);
    } else if fields.contains_key("look_must") {
        return Err("--look-must needs --look 'KIND ARG'".into());
    }
    Ok((row.as_object().cloned().unwrap_or_default(), near))
}

pub(crate) fn waits_for(fields: &Map<String, Value>) -> String {
    let said = flag(fields, "waits_for").unwrap_or("").trim();
    if said == "none" { String::new() } else { said.to_owned() }
}

/// A `--due` measured from `now`: the instant it asked for and the word that asked it.
#[derive(Clone)]
pub(crate) struct Asked {
    pub at: f64,
    pub word: String,
}

/// `Some(line)` is the one line said; the date stands at the priority's limit. A row already past its own due is
/// left alone here — `task.due_move_max_h` bounds that move instead, and a limit shorter than the move it is
/// measured from would pull a late row nearer than it stands. A priority `tasks.due_max_h` does not name has no
/// furthest date, and an empty setting names none at all (the rollback).
pub(crate) fn due_far(settings: &Settings, priority: &str, asked: &Asked, now: f64, past_due: bool, reason: &str) -> Option<String> {
    let max_s = *settings.due_max_h.get(priority)?;
    // Both readings are spans out from `now`: an ISO-8601 stamp is an instant, a duration word is a span.
    if asked.at - now <= max_s || past_due || !reason.trim().is_empty() {
        return None;
    }
    let hours = |s: f64| format!("{:.1}", s / 3600.0).trim_end_matches(".0").to_owned();
    Some(format!(
        "due brought near: {} is {}h out, past this priority's tasks.due_max_h ({}h); filed {} instead. \
         Name what it waits for with --waits-for TEXT to keep the further date",
        repr(&asked.word),
        hours(asked.at - now),
        hours(max_s),
        iso(now + max_s)
    ))
}

pub(crate) struct Clocks {
    pub due: Value,
    pub recheck: Value,
    pub near: Option<String>,
}

pub(crate) fn clock_of(record: &Record, fields: &Map<String, Value>, now: f64) -> Result<Clocks, String> {
    let mut due = Value::Null;
    let mut near = None;
    if let Some(word) = flag(fields, "due") {
        let zone = fleetd_chat::askdue::zone(&fleetd_chat::settings::Settings::new(record.root()));
        let at = parse_when_zone(word, now, &zone).ok_or_else(|| format!("--due wants NNs/NNm/NNh/NNd or an ISO-8601 UTC time, got {}", repr(word)))?;
        if at <= now { return Err(format!("--due {word} is already past ({} on the owner's clock) — a late item is filed late, not paged on arrival", named_in_zone(at, &zone))); }
        let asked = Asked { at, word: word.to_owned() };
        let priority = flag(fields, "priority").map(str::to_ascii_uppercase).unwrap_or_default();
        near = due_far(&record.settings, &priority, &asked, now, false, &waits_for(fields));
        let at = near.as_ref().map_or(at, |_| now + record.settings.due_max_h.get(&priority).copied().unwrap_or(0.0));
        due = if parse_duration(word).is_some() { Value::from(at) } else { Value::from(at as i64) };
    }
    let mut recheck = Value::Null;
    if let Some(word) = flag(fields, "recheck") {
        let n = parse_duration(word).ok_or_else(|| format!("--recheck wants NNs/NNm/NNh/NNd, got {}", repr(word)))?;
        if n < record.settings.recheck_min_s {
            return Err(format!("--recheck {word} is under the {}s minimum", record.settings.recheck_min_s));
        }
        recheck = Value::from(n);
    }
    let waits = fields.get("after").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    if due.is_null() && recheck.is_null() && !waits {
        return Err("refused: no due time and no recheck time. Open work with no clock goes stale silently — give it --due WHEN or --recheck DUR".into());
    }
    Ok(Clocks { due, recheck, near })
}

pub(crate) fn stamp(row: &mut Row, ev: &str, by: &str, note: Value, now: f64) {
    row.insert("ev".into(), Value::from(ev));
    row.insert("by".into(), Value::from(by));
    row.insert("note".into(), note);
    row.insert("at".into(), Value::from(now));
    row.insert("ts".into(), Value::from(iso(now)));
}
