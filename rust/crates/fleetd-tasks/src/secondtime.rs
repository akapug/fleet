//! A row opened here says in its title what he had to say twice, both dates and, when no mechanism was built for it, that none was found. It
//! closes only on something that runs ([`runs`]). Nobody is paged for a second time; every third time he says it, the lead
//! gets one act with the count.
//!
//! The row's own fields: `second_time` ({"said": [{"id","at","earlier","earlier_at","subject"}], "opened"|"day": UTC day,
//! "acted": {matter key: times}}), `reasks` (how often he said it) and `reask_days` ({"YYYY-MM-DD": n}, by the UTC day HE said
//! it), which the scoreboard's `owner_repeats_today` sums.

use serde_json::{json, Map, Value};

use crate::record::{self, Expect, Row};
use crate::{clock, lanes, settings, text, verbs, Tasks};

/// The field that makes a row one of these.
pub const FIELD: &str = "second_time";
/// The one thing a close of such a row must show, quoted in the close like any row's criterion.
pub const CRITERION: &str = "something that runs now stops this";
/// The kinds a close may name, each with its NAME: a file of the row's project, or a settings key.
pub const RUNNERS: [&str; 4] = ["test", "guard", "loop", "setting"];
/// A wrong reading's way out: the model misread him, so there is nothing to stop.
pub const MISREAD: &str = "misread:";
/// Every row carries a clock; this one asks its owner to look again after a week.
const RECHECK_S: f64 = 7.0 * 86_400.0;
const QUOTE_CHARS: usize = 400;
const TITLE_CHARS: usize = 160;

/// One message of his that says a matter came up before.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Said {
    /// The message's id and stamp in the owner's record, and what he wrote.
    pub id: String,
    pub at: String,
    pub words: String,
    /// What came up before, in a few plain words.
    pub subject: String,
    /// The earlier message the reader named: (id, stamp, words).
    pub earlier: Option<(String, String, String)>,
    /// What the reader named as the same matter: a [`Matter::key`], or the id of an ordinary open task.
    pub same: Option<String>,
    /// For a new row: what should have caught it, "none found" with what was searched; empty when that is not known.
    pub mechanism: String,
}

/// What a saying did to the record.
#[derive(Clone, Debug, PartialEq)]
pub struct Landed {
    pub row: String,
    pub how: How,
    /// How often he has now said it, the first time included.
    pub times: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Counted on a row that was already open.
    Joined,
    /// A row of its own.
    Opened,
    /// Past the day's rows, or with no earlier message named: into the one row that holds the rest of the day.
    DayRow,
}

/// A matter already on the record. The row of a day's rest holds several, one per subject.
#[derive(Clone, Debug, PartialEq)]
pub struct Matter {
    /// `task/N`, or `task/N#k` for the k-th matter of a row that holds several.
    pub key: String,
    pub row: String,
    pub subject: String,
    pub closed: bool,
    /// How often he said it, the first time included.
    pub times: u64,
    /// Every message id the row holds for it, his repeats and the earlier ones they point at.
    pub ids: Vec<String>,
}

fn said_of(row: &Row) -> impl Iterator<Item = &Row> {
    row.get(FIELD).and_then(|f| f.get("said")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
}

fn matters(row: &Row) -> Vec<Matter> {
    let id = record::s(row, "id");
    let day = is_day_row(row);
    let mut out: Vec<(Option<u64>, Matter)> = Vec::new();
    for entry in said_of(row) {
        let subject = record::s(entry, "subject");
        let slot = day.then(|| entry.get("matter").and_then(Value::as_u64).filter(|n| *n >= 1)).flatten();
        let at = out.iter().enumerate().position(|(idx, (held, m))| match slot {
            Some(n) => held.unwrap_or((idx + 1) as u64) == n,
            None => held.is_none() && m.subject == subject,
        }).unwrap_or_else(|| {
            out.push((slot, Matter { key: id.to_owned(), row: id.to_owned(), subject: subject.to_owned(), closed: record::closed(row), times: 1, ids: Vec::new() }));
            out.len() - 1
        });
        out[at].1.times += 1;
        out[at].1.ids.extend(["id", "earlier"].into_iter().map(|k| record::s(entry, k)).filter(|v| !v.is_empty()).map(str::to_owned));
    }
    let mut out: Vec<Matter> = out.into_iter().map(|(_, m)| m).collect();
    if day {
        for (k, m) in out.iter_mut().enumerate() { m.key = format!("{id}#{}", k + 1); }
    }
    out
}

/// Every matter on `r`, oldest task first (deterministic numeric order so `.rev().take(MATTERS_MAX)` keeps the newest).
/// native-only: the repeats this door itself counted, natively
fn all_matters(r: &record::Record) -> Vec<Matter> {
    let mut rows: Vec<&Row> = r.records().filter(|row| said_of(row).next().is_some()).collect();
    rows.sort_by(|a, b| {
        let (ia, ib) = (record::s(a, "id"), record::s(b, "id"));
        verbs::task_number(ia).unwrap_or(0).cmp(&verbs::task_number(ib).unwrap_or(0)).then_with(|| ia.cmp(ib))
    });
    rows.into_iter().flat_map(matters).collect()
}

fn is_day_row(row: &Row) -> bool {
    row.get(FIELD).and_then(|f| f.get("day")).is_some_and(Value::is_string)
}

/// Whether the reader opened this row itself (a repeat counted on somebody's ordinary task leaves that task's own close
/// criterion alone).
pub(crate) fn opened_here(row: &Row) -> bool {
    row.get(FIELD).is_some_and(|f| f.get("day").is_some_and(Value::is_string) || f.get("opened").is_some_and(Value::is_string))
}

fn day_of(at: &str) -> String {
    at.chars().take(10).collect()
}

fn quote(raw: &str, max: usize) -> String {
    let flat = text::collapse(raw);
    if flat.chars().count() <= max { return flat; }
    format!("{}…", flat.chars().take(max - 1).collect::<String>())
}

/// What he had to say twice, both dates, and what should have caught it: a new row's first line.
fn headline(said: &Said) -> String {
    let first = said.earlier.as_ref().map_or("an earlier day the reader could not find".to_owned(), |e| day_of(&e.1));
    let caught = if said.mechanism.is_empty() { String::new() } else { format!(" Should have caught it: {}.", quote(&said.mechanism, TITLE_CHARS)) };
    format!("He had to say twice ({first} and {}): {}.{caught}", day_of(&said.at), quote(&said.subject, TITLE_CHARS))
}

fn note(said: &Said) -> String {
    let earlier = match &said.earlier {
        Some((id, at, words)) => format!(" Earlier, {at} [{id}]: \"{}\"", quote(words, QUOTE_CHARS)),
        None => " The reader named no earlier message.".to_owned(),
    };
    format!("He said it at {} [{}]: \"{}\".{earlier}", said.at, said.id, quote(&said.words, QUOTE_CHARS))
}

/// `row` with this saying counted under `subject` (and 1-based `matter` slot on a day row): the message, its day's
/// count, his words as a comment under `head`.
fn with_saying(row: &mut Row, said: &Said, subject: &str, matter: Option<u64>, head: &str, by: &str, now: f64) {
    let mut entry = json!({"id": said.id, "at": said.at, "subject": subject,
        "earlier": said.earlier.as_ref().map(|e| e.0.as_str()), "earlier_at": said.earlier.as_ref().map(|e| e.1.as_str())});
    if let (Some(slot), Some(obj)) = (matter, entry.as_object_mut()) {
        obj.insert("matter".into(), Value::from(slot));
    }
    if !row.get(FIELD).is_some_and(Value::is_object) { row.insert(FIELD.into(), json!({})); }
    if let Some(held) = row.get_mut(FIELD).and_then(Value::as_object_mut) {
        match held.get_mut("said").and_then(Value::as_array_mut) {
            Some(list) => list.push(entry),
            None => { held.insert("said".into(), json!([entry])); }
        }
    }
    let n = row.get("reasks").and_then(Value::as_u64).unwrap_or(0);
    row.insert("reasks".into(), Value::from(n.saturating_add(1)));
    let mut days = row.get("reask_days").and_then(Value::as_object).cloned().unwrap_or_default();
    let day = day_of(&said.at);
    let n = days.get(&day).and_then(Value::as_u64).unwrap_or(0);
    days.insert(day, Value::from(n.saturating_add(1)));
    row.insert("reask_days".into(), Value::Object(days));
    let mut comments = row.get("comments").and_then(Value::as_array).cloned().unwrap_or_default();
    comments.push(json!({"by": by, "text": format!("{head}{}", note(said)), "at": now}));
    row.insert("comments".into(), Value::Array(comments));
    row.insert("touched".into(), Value::from(now));
}

/// The rows `said` should point at besides its own: tasks he or the earlier message named, and rows whose refs name the
/// earlier message.
fn links<'a>(rows: impl Iterator<Item = &'a Row>, said: &Said) -> Vec<String> {
    let mut words = said.words.clone();
    if let Some((_, _, w)) = &said.earlier { words.push(' '); words.push_str(w); }
    let named: Vec<&str> = words.split(|c: char| !(c.is_ascii_alphanumeric() || c == '/'))
        .filter(|w| w.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))).collect();
    let earlier = said.earlier.as_ref().map(|e| e.0.as_str()).filter(|id| id.len() >= 8);
    let mut out: Vec<String> = rows.filter_map(|row| {
        let id = record::s(row, "id");
        let refs = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        let cites = earlier.is_some_and(|e| refs.into_iter().any(|r| r.contains(e)));
        (named.contains(&id) || cites).then(|| id.to_owned())
    }).collect();
    out.truncate(6);
    out
}

/// Every EVERY-th time he says one thing, the lead gets an act.
const ACT_EVERY: u64 = 3;

impl Tasks {
    /// Every matter on the record, open and closed, oldest first.
    pub fn second_time_matters(&self) -> Result<Vec<Matter>, String> {
        self.with_record(|r| {
            r.refresh()?;
            Ok(all_matters(r))
        })
    }

    /// The open tasks that hold no repeat yet, as (id, title): what a repeat may turn out to be about.
    /// native-only: the rows a repeat may be counted on: the count is a native write, so a repeat of a routed task opens its own row
    pub fn second_time_tasks(&self) -> Result<Vec<(String, String)>, String> {
        self.with_record(|r| {
            r.refresh()?;
            Ok(r.records().filter(|row| record::s(row, "kind") == "task" && !record::closed(row) && said_of(row).next().is_none())
                .map(|row| (record::s(row, "id").to_owned(), record::s(row, "title").to_owned())).collect())
        })
    }

    /// Count that he said a matter came up before. The open row that holds the earlier message, else the open row the
    /// reader named, takes it; otherwise a row opens, or, past `rows_per_day` that day or with no earlier message, the day's one shared row takes it. A
    /// message already held is not counted twice. Every third time, the lead gets one act; an act the chat refused is
    /// owed and sent when the same message is recorded again.
    pub fn second_time(&self, said: &Said, by: &str, rows_per_day: usize) -> Result<Landed, String> {
        if said.id.is_empty() || said.at.chars().count() < 10 || said.subject.trim().is_empty() {
            return Err("a second-time row needs the message's id, its stamp and what came up before".into());
        }
        let st = settings::Settings::load(self.root())?;
        // The union's lock is always taken before the record's; a new id is minted past every id the union holds.
        let held = self.union_rows(&st)?;
        let past = held.rows.keys().filter_map(|id| verbs::task_number(id)).max().unwrap_or(0);
        let owner = matter_owner(self.root(), &st, said);
        let how = self.with_record(|record| record.locked(|r| place(r, said, by, rows_per_day.max(1), past, &owner)))?;
        let mine = |m: &Matter| m.ids.contains(&said.id);
        let matter = self.second_time_matters()?.into_iter().find(|m| m.row == how.0 && mine(m))
            .ok_or_else(|| format!("{}: the row does not hold the message just recorded", how.0))?;
        self.second_time_act(&matter, by, &st.integrator_seat)?;
        Ok(Landed { row: how.0, how: how.1, times: matter.times })
    }

    /// The lead's act for a matter said a third, sixth, ... time, once each.
    fn second_time_act(&self, m: &Matter, by: &str, lead: &str) -> Result<(), String> {
        let owed = |row: &Row| {
            let acted = row.get(FIELD).and_then(|f| f.get("acted"))
                .and_then(|a| a.get(&m.key).or_else(|| (!is_day_row(row)).then(|| a.get(&m.subject)).flatten()))
                .and_then(Value::as_u64).unwrap_or(0);
            !record::closed(row) && m.times >= ACT_EVERY && m.times / ACT_EVERY > acted / ACT_EVERY
        };
        if lead.is_empty() || !self.with_record(|r| Ok(r.get(&m.row).is_some_and(owed)))? {
            return Ok(());
        }
        let text = format!("[ACT] {}: the owner has now said this {} times: {}. Make it stop by something that runs, or say who does and by when; then close the row on it.",
            m.key, m.times, quote(&m.subject, TITLE_CHARS));
        self.chat_port().dm(lead, &text, by).map_err(|e| format!("{}: the lead's act was not sent: {e}", m.row))?;
        self.with_record(|record| record.locked(|r| {
            let current = r.full(&m.row)?.ok_or_else(|| format!("{}: no such record", m.row))?;
            if !owed(&current) {
                return Ok(());
            }
            let mut row = bumped(&current);
            if let Some(held) = row.get_mut(FIELD).and_then(Value::as_object_mut) {
                let mut acted = held.get("acted").and_then(Value::as_object).cloned().unwrap_or_default();
                acted.insert(m.key.clone(), Value::from(m.times));
                held.insert("acted".into(), Value::Object(acted));
            }
            verbs::stamp(&mut row, "second-time-act", by, Value::from(m.times), clock::now());
            r.publish(row, Expect::Row(&current)).map(|_| ())
        }))
    }
}

fn bumped(current: &Row) -> Row {
    let mut row = current.clone();
    let rev = current.get("rev").and_then(Value::as_u64).unwrap_or(0);
    row.insert("rev".into(), Value::from(rev.saturating_add(1)));
    row
}

fn push_ask(asks: &mut Vec<String>, ask: &str) {
    let ask = ask.trim().trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '"' | '\'' | '`'));
    if ask.len() > 2 && !ask.contains("://") && !asks.iter().any(|a| a == ask) {
        asks.push(ask.to_owned());
    }
}

fn matter_asks(said: &Said) -> Vec<String> {
    let mut text = format!("{} {}", said.subject, said.words);
    if let Some((_, _, earlier)) = &said.earlier {
        text.push(' ');
        text.push_str(earlier);
    }
    let mut asks = Vec::new();
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')));
        if token.contains('/') {
            push_ask(&mut asks, token);
        }
    }
    for word in fleetd_seats::realms::words(&text) {
        push_ask(&mut asks, &word);
    }
    asks
}

fn matter_owner(global: &std::path::Path, st: &settings::Settings, said: &Said) -> String {
    let asks = matter_asks(said);
    let ask_refs: Vec<&str> = asks.iter().map(String::as_str).collect();
    let root = settings::measured_checkout(st);
    crate::keeper_of(global, root.as_deref(), &ask_refs)
        .filter(|seat| !seat.is_empty())
        .unwrap_or_else(|| st.integrator_seat.clone())
}

/// The one write of [`Tasks::second_time`], under the record's lock.
/// native-only: the row a repeat is counted on, which is written natively; a new id is minted past the union's
fn place(r: &mut record::Record, said: &Said, by: &str, rows_per_day: usize, past: u64, owner: &str) -> Result<(String, How), String> {
    let all = all_matters(r);
    if let Some(m) = all.iter().find(|m| r.get(&m.row).is_some_and(|row| said_of(row).any(|x| record::s(x, "id") == said.id))) {
        return Ok((m.row.clone(), How::Joined));
    }
    let now = clock::now();
    let chain = |m: &&Matter| said.earlier.as_ref().is_some_and(|e| m.ids.contains(&e.0));
    let named = |m: &&Matter| said.same.as_deref() == Some(m.key.as_str());
    let open = |pick: &dyn Fn(&&Matter) -> bool| all.iter().filter(|m| !m.closed).find(|m| pick(m));
    let joins = open(&chain).or_else(|| open(&named)).map(|m| {
        let slot = m.key.split_once('#').and_then(|(_, k)| k.parse::<u64>().ok());
        (m.row.clone(), m.subject.clone(), slot)
    }).or_else(|| {
        // An ordinary task no repeat was counted on yet: his first ask is its title.
        let row = r.get(said.same.as_deref()?)
            .filter(|row| record::s(row, "kind") == "task" && !record::closed(row) && !is_day_row(row) && said_of(row).next().is_none())?;
        Some((record::s(row, "id").to_owned(), record::s(row, "title").to_owned(), None))
    });
    if let Some((id, subject, slot)) = joins {
        let current = r.full(&id)?.ok_or_else(|| format!("{id}: no such record"))?;
        let mut row = bumped(&current);
        with_saying(&mut row, said, &subject, slot, "", by, now);
        verbs::stamp(&mut row, "second-time", by, Value::from(said.id.as_str()), now);
        r.publish(row, Expect::Row(&current))?;
        return Ok((id, How::Joined));
    }
    let day = day_of(&said.at);
    let of_day = |row: &Row, key: &str| row.get(FIELD).and_then(|f| f.get(key)).and_then(Value::as_str) == Some(day.as_str());
    let shares = said.earlier.is_none() || r.records().filter(|row| of_day(row, "opened")).count() >= rows_per_day;
    let subject = quote(&said.subject, TITLE_CHARS);
    let shared = r.records().find(|row| shares && of_day(row, "day") && !record::closed(row)).cloned();
    if let Some(current) = shared {
        let id = record::s(&current, "id").to_owned();
        let mut row = bumped(&current);
        let k = matters(&current).len() as u64 + 1;
        with_saying(&mut row, said, &subject, Some(k), &format!("#{k} {} ", headline(said)), by, now);
        row.insert("title".into(), Value::from(day_title(&day, matters(&row).len())));
        verbs::stamp(&mut row, "second-time", by, Value::from(said.id.as_str()), now);
        r.publish(row, Expect::Row(&current))?;
        return Ok((id, How::DayRow));
    }
    let mut refs = vec![format!("owner:{}", said.id)];
    refs.extend(said.earlier.iter().map(|e| format!("owner:{}", e.0)));
    refs.extend(all.iter().filter(|m| m.closed).find(|m| chain(m) || named(m)).map(|m| m.row.clone()));
    for link in links(r.records(), said) { if !refs.contains(&link) { refs.push(link); } }
    let id = format!("task/{}", r.ids().filter_map(|id| verbs::task_number(id)).max().unwrap_or(0).max(past) + 1);
    let mut row: Row = json!({
        "id": id, "kind": "task", "state": "open", "rev": 1, "created": now, "touched": now,
        "title": if shares { day_title(&day, 1) } else { headline(said) }, "owner": if owner.is_empty() { "unowned" } else { owner }, "priority": null,
        "about": crate::update::OWN_PROJECT, "next": format!("Find why it came back, then make it stop by something that runs. {}", way_out()),
        "due": null, "recheck_s": RECHECK_S, "check": null, "criteria": [CRITERION], "refs": refs, "round": null, "rounds": 0,
        "slowed": null, "told": null, "paged": null, "closed": null,
    }).as_object().cloned().unwrap_or_default();
    row.insert(FIELD.into(), if shares { json!({"day": day}) } else { json!({"opened": day}) });
    let head = if shares { format!("#1 {} ", headline(said)) } else { String::new() };
    with_saying(&mut row, said, &subject, shares.then_some(1), &head, by, now);
    verbs::stamp(&mut row, "add", by, Value::Null, now);
    r.publish(row, Expect::Absent)?;
    Ok((id, if shares { How::DayRow } else { How::Opened }))
}

fn day_title(day: &str, n: usize) -> String {
    format!("Said before on {day}, with no row of their own: {n} matter{} (one numbered comment each)", if n == 1 { "" } else { "s" })
}

/// How such a row is closed, in one line.
pub fn way_out() -> String {
    format!("Close it with \"{CRITERION}: stopped by test|guard|loop PATH\" (a file of its project or of one the landing lands, or PROJECT:PATH) or \"stopped by setting KEY\"; \
a wrong reading closes with \"{MISREAD} WHY\"; a day's shared row answers each matter: \"#1 stopped by ...; #2 {MISREAD} ...\"")
}

/// Whether `own`, a close's own text, shows for every matter of `row` something that runs or a misreading.
pub(crate) fn runs(root: &std::path::Path, project: Option<&str>, row: &Row, own: &str) -> Result<(), String> {
    let one = |own: &str| match own.trim().strip_prefix(MISREAD) {
        Some(why) if why.trim().is_empty() => Err(format!("say what he meant: {MISREAD} WHY")),
        Some(_) => Ok(()),
        None => stopped_by(root, project, own).map(|_| ()),
    };
    if !is_day_row(row) {
        return one(own);
    }
    for k in 1..=matters(row).len() {
        let mark = format!("#{k} ");
        let answer = own.split_once(mark.as_str()).map(|(_, rest)| rest.split(" #").next().unwrap_or("")).unwrap_or("");
        one(answer.trim_end_matches([';', ' '])).map_err(|why| format!("matter #{k}: {why}"))?;
    }
    Ok(())
}

/// What a close of a second-time row names as running, checked: a test, guard or loop is a file in the row's project (a
/// `::name` or `:line` after it is allowed), a setting is a key of a shipped catalog. `reason` is the close's own text.
fn stopped_by(root: &std::path::Path, project: Option<&str>, reason: &str) -> Result<&'static str, String> {
    let refused = |why: String| Err(format!("this row holds words he had to say again, so prose does not close it: {why}. {}", way_out()));
    let Some((_, tail)) = reason.rsplit_once("stopped by ") else { return refused("the close names nothing that runs".into()) };
    let mut words = tail.split_whitespace();
    let kind = words.next().unwrap_or("");
    let Some(kind) = RUNNERS.into_iter().find(|r| *r == kind) else { return refused(format!("{kind:?} is none of {}", RUNNERS.join(", "))) };
    let name = words.next().unwrap_or("").trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')')).trim_end_matches('.');
    if name.is_empty() { return refused(format!("the {kind} has no name")); }
    if kind == "setting" {
        use fleetd_store::settings::catalog::Catalog;
        let (fleet, fab) = Catalog::shipped_merged_arcs();
        let known = fleet.default_of(name).is_some() || fab.default_of(name).is_some();
        return if known { Ok(kind) } else { refused(format!("no shipped settings catalog has the key {name}")) };
    }
    let projects: Map<String, Value> = lanes::projects(root).map_err(|e| format!("the project registry does not read ({e}), so the {kind} cannot be checked"))?;
    // `PROJECT:PATH` names a guard that lives with another project; anything else before a colon is the path itself.
    let (named, file) = match name.split_once(':') { Some((p, rest)) if projects.contains_key(p) => (Some(p), rest), _ => (None, name) };
    let path = std::path::Path::new(file.split(':').next().unwrap_or(""));
    if path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) || path.as_os_str().is_empty() {
        return refused(format!("{name} is not a path inside the project"));
    }
    // A project's registered folder may hold none of its code, so what the landing lands is looked in too.
    let settings = settings::Settings::load(root)?;
    let project = project.unwrap_or(crate::update::OWN_PROJECT);
    let looked: Vec<&str> = match named {
        Some(other) => vec![other],
        None => std::iter::once(project).chain(settings.landed_projects.iter().map(String::as_str)).collect(),
    };
    let held = |p: &&str| crate::commitproof::project_checkouts(root, p, &settings.union_fab_home).iter().any(|dir| dir.join(path).is_file());
    if looked.iter().any(held) { Ok(kind) } else { refused(format!("{name} is not a file of project {}", looked.join(", nor of "))) }
}
