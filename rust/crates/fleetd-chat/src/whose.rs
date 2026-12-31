//! Whose is what a row asks for?
//!
//! Rather silent than wrong: only a seat whose record says the role expert is spoken for (a worker takes any row of its
//! project), and the claims are read only for a row that hands such a seat work.

use crate::address;
use crate::settings::Settings;
use fleetd_seats::realms::{Claim, Keeper, Realms, WEAK_WORDS};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// How far behind an `@seat` its tag may stand and still be asked of that seat.
const BESIDE: usize = 40;
/// A sentence shorter than this (`now.`) is a heading: the next one is read with it.
const SENTENCE_WORDS: usize = 4;

/// One task row by its id (`task/N`), where the resident binds its record; None says nothing of that row.
pub type RowReader = dyn Fn(&str) -> Option<Value> + Send + Sync;

pub struct Whose<'a> {
    /// The estate's `_global`, its front state root and its chat folder.
    pub global: &'a Path,
    pub state_root: &'a Path,
    pub chat_dir: &'a Path,
    pub settings: &'a Settings,
    pub rows: Option<&'a RowReader>,
}

/// The paths `text` names: what holds a slash and is no row, lane or URL.
fn paths_in(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "()[]<>`'\",;".contains(c)).map(|w| w.trim_end_matches(['.', ':']))
        .filter(|w| w.contains('/') && !w.contains("://") && !["task/", "goal/", "lane/", "@"].iter().any(|not| w.starts_with(not)))
}

fn tasks_in(text: &str) -> impl Iterator<Item = String> + '_ {
    text.match_indices("task/").filter_map(|(at, head)| {
        let digits: String = text[at + head.len()..].chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then(|| format!("task/{digits}"))
    })
}

/// The first sentence of `after` (and the next while it is only a heading), without the names and links in it.
fn sentence(after: &str) -> String {
    let mut words: Vec<&str> = Vec::new();
    for word in after.split_whitespace() {
        if !word.starts_with('@') && !word.contains("://") {
            words.push(word);
        }
        if word.ends_with(['.', '?', '!']) && words.len() >= SENTENCE_WORDS { break; }
    }
    words.join(" ")
}

/// `@name` tokens of `part`, each with the byte its name ends at.
fn names_in(part: &str) -> impl Iterator<Item = (usize, &str)> {
    part.match_indices('@').filter_map(|(at, _)| {
        let rest = &part[at + 1..];
        let len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))).unwrap_or(rest.len());
        let name = rest[..len].trim_end_matches('.');
        (!name.is_empty()).then(|| (at + 1 + name.len(), name))
    })
}

/// Each ask of `text`: the seat beside an [ACT] and what stands after the tag, on its line. `dm` is the seat of a row
/// that names none.
fn asks<'t>(text: &'t str, dm: Option<&'t str>) -> Vec<(&'t str, &'t str)> {
    let mut out = Vec::new();
    for line in text.lines() {
        for (at, _) in line.match_indices('[') {
            let Some(end) = line[at..].find(']').map(|n| at + n + 1) else { continue };
            let tag = &line[at..end];
            // A tag in code is one being talked about.
            if !address::has_tag(tag, "ACT") || line[..at].matches('`').count() % 2 == 1 { continue; }
            let before = names_in(&line[..at]).last().filter(|(ends, _)| at - ends <= BESIDE).map(|(_, name)| name);
            let after = line[end..].trim_start();
            let named = before.or_else(|| after.starts_with('@').then(|| names_in(after).next().map(|(_, n)| n)).flatten()).or(dm);
            if let Some(to) = named {
                out.push((to, after));
            }
        }
    }
    out
}

impl Whose<'_> {
    fn on(&self) -> bool {
        true
    }

    fn expert(&self, seat: &str) -> bool {
        fleetd_seats::keycheck::recorded_role(self.global, self.state_root, seat).ok().flatten().as_deref() == Some("expert")
    }

    fn project(&self, seat: &str) -> Option<String> {
        fleetd_seats::keycheck::recorded_lending_facts(self.global, self.state_root, seat).ok().flatten()?.0
    }

    fn realms<'s>(&'s self, setting: &'s dyn Fn(&str) -> Option<Value>) -> Realms<'s> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        Realms { global: self.global, state_root: self.state_root, chat_dir: Some(self.chat_dir), setting, now }
    }

    /// The line for a row `by` sends: the first ask in it that is another seat's to do.
    pub fn of_text(&self, by: &str, dm: Option<&str>, text: &str) -> Option<String> {
        if !self.on() { return None; }
        let mut asked = asks(text, dm);
        asked.retain(|(to, ..)| !crate::names::recipient_matches(to, by) && self.expert(to));
        if asked.is_empty() { return None; }
        let setting = |key: &str| self.settings.lookup(key);
        let realms = self.realms(&setting);
        let claims = realms.claims();
        asked.into_iter().find_map(|(to, after)| {
            // The ask's own sentence only: what a row cites further on is evidence, not the matter.
            let said = sentence(after);
            // A read is asked of a reader, whoever keeps what is read.
            let low = said.to_lowercase();
            if ["read first", "read-first", "read after", "read-after"].iter().any(|ask| low.contains(ask)) { return None; }
            let rows: Vec<Value> = self.rows.map(|read| tasks_in(&said).filter_map(|id| read(&id)).collect()).unwrap_or_default();
            let paths: Vec<&str> = paths_in(&said).collect();
            let refs: Vec<&str> = rows.iter().flat_map(|r| ref_paths(&r["refs"])).collect();
            let titles: Vec<String> = rows.iter().filter_map(|r| r["title"].as_str()).map(sentence).collect();
            let words: Vec<&str> = titles.iter().map(String::as_str).chain([said.as_str()]).collect();
            self.judge(&realms, &claims, by, to, &[paths, refs], &words, Some(after))
        })
    }

    /// The line for `by` making `to` the owner of `rows`: the first of them that is another seat's.
    pub fn of_rows<'r>(&self, by: &str, to: &str, rows: impl IntoIterator<Item = &'r Map<String, Value>>) -> Option<String> {
        if !self.on() || !self.expert(to) { return None; }
        let setting = |key: &str| self.settings.lookup(key);
        let realms = self.realms(&setting);
        let mut claims = realms.claims();
        // As in `expert who`, common words must not create a tie or win one.
        for claim in &mut claims {
            claim.words.retain(|word| !WEAK_WORDS.contains(&word.as_str()));
        }
        rows.into_iter().find_map(|row| {
            let title = sentence(row.get("title").and_then(Value::as_str).unwrap_or_default());
            // The owner may keep the subject even when another seat keeps a cited file.
            let asked = fleetd_seats::realms::words(&title).into_iter().collect();
            if claims.iter().any(|c| crate::names::recipient_matches(to, &c.seat) && c.holds_word(&asked) > 0) { return None; }
            let refs: Vec<&str> = row.get("refs").into_iter().flat_map(ref_paths).collect();
            self.judge(&realms, &claims, by, to, &[refs], &[&title], None)
        })
    }

    /// The first tier of paths, else of words, that anybody keeps decides; only a task title may suggest a pair.
    #[allow(clippy::too_many_arguments)]
    fn judge(&self, realms: &Realms<'_>, claims: &[Claim], by: &str, to: &str, paths: &[Vec<&str>], words: &[&str], chat: Option<&str>) -> Option<String> {
        // A program that posts has no record, and nobody reads the line there.
        self.project(by)?;
        let project = self.project(to)?;
        let ours: Vec<Claim> = claims.iter().filter(|c| self.project(&c.seat).as_deref() == Some(project.as_str())).cloned().collect();
        let by_path = paths.iter().map(|tier| tier.iter().map(|p| realms.keeper(&ours, p, None)).filter(|k| *k != Keeper::Nobody).collect::<Vec<_>>());
        let by_word = words.iter().map(|said| Some(realms.keeper(&ours, said, None)).filter(|k| *k != Keeper::Nobody).map(|k| (k, *said)));
        let (seat, why) = match by_path.into_iter().find(|found| !found.is_empty()) {
            Some(found) => match &found[0] {
                Keeper::One { seat, why } if found.iter().all(|k| matches!(k, Keeper::One { seat: other, .. } if other == seat)) => (seat.clone(), why.clone()),
                _ => return None,
            },
            None => {
                let (found, said) = by_word.flatten().next()?;
                let (seat, why) = match found {
                    Keeper::One { seat, why } => (seat, why),
                    Keeper::Two { mut seats } if chat.is_none() => {
                        seats.sort();
                        let [a, b] = seats.as_slice() else { return None };
                        if seats.iter().any(|seat| crate::names::recipient_matches(to, seat)) { return None; }
                        return Some(format!("this looks like {a}'s or {b}'s area"));
                    }
                    _ => return None,
                };
                if let Some(all) = chat {
                    // The addressee's own words stand on the ask's line too: it may well be its work.
                    let asked: BTreeSet<String> = format!("{said} {all}").to_lowercase().split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_'))).map(str::to_owned).collect();
                    if ours.iter().any(|c| c.seat == to && c.holds_word(&asked) > 0) { return None; }
                    // A match of common words alone names nobody.
                    if why.strip_prefix("its words: ").is_some_and(|hit| hit.split(", ").all(|h| WEAK_WORDS.contains(&h))) { return None; }
                }
                (seat, why)
            }
        };
        let same = |name: &str| crate::names::recipient_matches(name, &seat);
        (!same(to) && !same(by)).then(|| format!("this is {seat}'s area; an expert's memory suffers from it ({why})"))
    }
}

/// The paths the refs of a task row name.
fn ref_paths(refs: &Value) -> impl Iterator<Item = &str> {
    refs.as_array().into_iter().flatten().filter_map(Value::as_str).flat_map(paths_in)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Home(std::path::PathBuf);
    impl Drop for Home {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn home() -> Home {
        let id = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let home = Home(std::env::temp_dir().join(format!("fleetd-chat-whose-{id}")));
        std::fs::create_dir_all(home.0.join("state/seats")).unwrap();
        std::fs::create_dir_all(home.0.join("state/chat")).unwrap();
        for (seat, role, project, area) in [("meta", "lead", "p", ""), ("orca", "expert", "p", "| Orca and panes"),
            ("console", "expert", "p", "crates/app-page | chat, the voice call"), ("tasks", "expert", "p", "crates/app-tasks | tasks, the call log"),
            ("hand", "worker", "p", ""), ("other", "expert", "q", "| panes elsewhere")] {
            std::fs::write(home.0.join(format!("state/seats/{seat}.json")), json!({"v": 2, "seat": seat, "role": role, "project": project, "area": area}).to_string()).unwrap();
        }
        home
    }

    #[test]
    fn a_self_filed_row_names_one_or_two_other_keepers() {
        let home = home();
        for (seat, area) in [("ember", "crates/ember | dregg"), ("box", "| wall, chat")] {
            std::fs::write(home.0.join(format!("state/seats/{seat}.json")), json!({"v": 2, "seat": seat, "role": "expert", "project": "p", "area": area}).to_string()).unwrap();
        }
        let whose = Whose { global: &home.0, state_root: &home.0.join("state"), chat_dir: &home.0.join("state/chat"), settings: &Settings::new(&home.0), rows: None };
        let note = |by: &str, title: &str, refs: &[&str]| {
            let row = json!({"title": title, "refs": refs});
            whose.of_rows(by, "ember", [row.as_object().unwrap()])
        };
        let pair = "this looks like box's or console's area";
        assert_eq!(note("ember", "the voice stops", &[]).as_deref(), Some("this is console's area; an expert's memory suffers from it (its words: voice)"));
        for by in ["meta", "ember"] {
            assert_eq!(note(by, "the wall and voice stop", &[]).as_deref(), Some(pair));
            assert_eq!(note(by, "dregg", &[]), None);
            assert_eq!(note(by, "voice and dregg stop", &[]), None);
            assert_eq!(note(by, "chat stops", &[]), None);
            assert_eq!(note(by, "voice stops", &["crates/ember/src/lib.rs"]), None);
            assert_eq!(note(by, "dregg", &["crates/app-page/src/lib.rs"]), None);
        }
        assert_eq!(whose.of_text("ember", Some("ember"), "[ACT] voice stops"), None);
        assert_eq!(whose.of_text("meta", Some("ember"), "[ACT] the wall and voice stop"), None);
    }

    #[test]
    fn a_row_that_asks_one_seat_for_anothers_area_is_told_whose_it_is() {
        let home = home();
        let (state, chat, settings) = (home.0.join("state"), home.0.join("state/chat"), Settings::new(&home.0));
        let task = |id: &str| (id == "task/7").then(|| json!({"title": "a row", "refs": ["crates/app-page/src/x.rs:12"]}));
        let whose = Whose { global: &home.0, state_root: &state, chat_dir: &chat, settings: &settings, rows: Some(&task) };
        let line = "this is console's area; an expert's memory suffers from it (its words: voice)";
        assert_eq!(whose.of_text("meta", None, "@orca [ACT] now: he is on the voice line. Read along.").as_deref(), Some(line));
        assert_eq!(whose.of_text("meta", Some("orca"), "[ACT] why does the voice stop?").as_deref(), Some(line), "a dm names its seat");
        assert_eq!(whose.of_text("meta", None, "@orca [ACT] task/7 is due.").as_deref(),
            Some("this is console's area; an expert's memory suffers from it (claims crates/app-page)"));
        for (quiet, why) in [("@orca [ACT] the call is slow", "two keep it"), ("@orca [ACT] the moods are wrong", "nobody keeps it"),
            ("@console [ACT] the voice is slow", "it is the seat's own"), ("@orca [ACT] the voice leaves its panes", "the seat's words stand in it too"),
            ("@orca [ACT] 3cc7 on the voice lane is ready for READ FIRST", "a read is asked of a reader"), ("@orca [ACT] the chat is slow", "a common word alone"), ("@orca [ACT] please shut the door. The voice is slow", "what follows the ask's sentence"),
            ("@orca the voice is slow", "nothing is asked"), ("@hand [ACT] the voice is slow", "a worker"), ("@meta [ACT] the voice is slow", "the lead"),
            ("@orca [ACT] fix crates/app-page/a.rs and crates/app-tasks/b.rs", "paths of two")] {
            assert_eq!(whose.of_text("meta", None, quiet), None, "{why}");
        }
        let row = |title: &str| Map::from_iter([("title".to_owned(), json!(title))]);
        assert_eq!(whose.of_rows("meta", "orca", [&row("the moods"), &row("the voice stops")]).as_deref(), Some(line));
        assert_eq!(whose.of_rows("console", "orca", [&row("the voice stops")]), None, "the keeper hands its own out");
        assert_eq!(whose.of_rows("meta", "hand", [&row("the voice stops")]), None, "a worker");

        // The post door says it to the sender, about a row it has just stored.
        let (store, wake) = (crate::store::ChatStore::new(&chat, &state).with_settings_root(&home.0), crate::wait::WakePlane::new());
        let me = crate::postop::Caller { name: "meta".into(), public_key_hex: String::new(), principal_id: None, project_id: None };
        let poster = crate::postop::Poster::new(&store, &settings, &wake, me);
        let sent = json!({"id": "aa11", "from": "meta", "ts": 1.0, "text": "@orca [ACT] he is on the voice line."});
        let (_, notes) = poster.echo(sent.as_object().unwrap(), "p", false, None, true);
        assert!(notes.iter().any(|n| n == line), "{notes:?}");
    }
}
