
use super::*;
use std::time::{Duration, Instant};

/// "Find a room" of a reader who may search: names and words in one field, which no address ever holds. The answer comes by
/// console_words.js into the form, which no draw of the page replaces.
pub(in crate::chat) fn form(what: &str) -> String {
    // The field has no name, so no submit of the browser's own puts it into an address; and the page has a byte bar.
    format!(r#"<form class="find words" onsubmit="press(event,this,'/console_words.js');return!1"><input placeholder="Find a {what}, or words" title="For older messages at one joined home, type in:LINE:ROOM words" aria-label="Find a {what}, or words"><output></output></form>"#)
}
const FOUND: usize = 30;
/// For his own rooms, and again for all joined homes together.
const WAIT: Duration = Duration::from_secs(1);

/// One find: when, its room, who, the words and where a press leads.
type Hit = (i64, String, String, String, String);

fn named(room: &str, name: &str) -> String {
    format!(r#"<a href="/chat/{}"><span class="rn">{}</span></a>"#, quote(room), esc(name))
}

pub(super) fn href(room: &str, id: &str, root: Option<&str>) -> String {
    let thread = root.map_or_else(String::new, |root| format!("&thread={}", quote(root)));
    format!("/chat/{}?last=200{thread}#{}", quote(room), quote(id))
}

/// The words around the first one found, so that it is seen in a long message.
fn around(said: &str, first: &str) -> String {
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = said.to_lowercase();
    let before = lower.find(first).map_or(0, |at| lower[..at].chars().count()).saturating_sub(60);
    let from = said.chars().skip(before).collect::<String>();
    format!("{}{}", if before > 0 { "..." } else { "" }, crate::look_home::clipped(&from, 200))
}

impl ChatPage {
    /// `POST /api/owner/chat/find`: the finds as the page draws them.
    pub fn find_words(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let input = payload.get("words").and_then(Value::as_str).unwrap_or("");
        // A plain search stays here. Only an explicit destination sends words to another home.
        let qualified = input.strip_prefix("in:").or_else(|| input.strip_prefix("meaning:"));
        let (scope, query, meaning) = match qualified.and_then(|s| s.split_once(char::is_whitespace)) {
            Some((scope, query)) if scope.contains(':') && !payload.contains_key("room") => (Some(scope), query, input.starts_with("meaning:")),
            _ => (payload.get("room").and_then(Value::as_str), input, false),
        };
        if scope.is_some() && query.chars().count() > 200 { return err_json(400, "Give at most 200 characters."); }
        let asked: String = query.chars().take(200).collect();
        let words = fleetd_room::SearchWords::parse(&asked);
        let Some(first) = words.first() else { return err_json(400, "Write a word to search for.") };
        let by = self.eyes_of(from);
        let names = &by.names;
        let (mut hits, mut notes): (Vec<Hit>, Vec<String>) = (Vec::new(), Vec::new());
        if let Some(scope) = scope {
            let Some((line, room)) = scope.split_once(':').filter(|(line, room)| !line.is_empty() && !room.is_empty()) else {
                return err_json(400, "Name one joined room as LINE:ROOM.");
            };
            let project = format!("{line}:");
            let Some((there, _)) = self.shared_for(&by.whose).into_iter().flat_map(|r| &r.homes)
                .find(|(there, _)| there.away(&project, "").is_some()) else { return err_json(404, "No such joined room.") };
            let search = fleetd_chat::fleets::RoomSearch { meaning, project: &project, room, words: &asked, seat: None,
                asked_by: None, current: &|| true, until: Instant::now() + fleetd_chat::fleets::JOINED_SEARCH_LIMIT };
            match there.search_room(search) {
                Ok(Some(lent)) => {
                    let Some((id, name)) = lent.rooms.first() else { return err_json(404, "No such joined room.") };
                    if meaning && lent.rows.is_empty() {
                        notes.push("No meaning matches found.".into());
                    } else if lent.rows.is_empty() {
                        notes.push(format!("No message holds these words. To send words separately for a meaning search, type meaning:{scope} followed by your words."));
                    }
                    let label = if meaning { "By meaning · " } else { "" };
                    for (e, look) in lent.rows {
                        let Some(text) = changed::words(&e, look.as_ref()) else { continue };
                        hits.push(((e.at / 1000) as i64, format!("{label}{} · {name}", lent.host), e.actor.name.clone(), text, href(id, &e.id, e.adds.root.as_deref())));
                    }
                }
                Ok(None) => return err_json(404, "No such joined room."),
                Err(why) => notes.push(why),
            }
            if !meaning { hits.sort_by(|a, b| b.0.cmp(&a.0)); }
            return results(vec![], hits, notes, first, true);
        }
        // Names first, as this box found them before: all he typed, in a room's name or in what he reads for it.
        let needle = asked.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let settings = self.settings.snapshot();
        let kept = self.shared.get().map(|rooms| rooms.configured()).unwrap_or_default();
        let mut rooms: Vec<String> = fleetd_chat::read::list_room_names(&self.store, true).unwrap_or_default().into_iter().filter(|room| !kept.contains(room) && by.sees(room)).filter_map(|room| {
            let shown = Some(roomname::shown(&settings, &room)).filter(|n| *n != room).unwrap_or_else(|| room_words(&room));
            (room.to_lowercase().contains(&needle) || shown.to_lowercase().contains(&needle)).then(|| named(&room, &shown))
        }).collect();
        let (own, stopped) = fleetd_chat::search::newest_holding(&self.store, &self.settings, &words, None, FOUND + 1, Instant::now() + WAIT, &by);
        if stopped { notes.push("Not all of your rooms were read in time.".to_owned()); }
        // A word in what another person may not read any more finds nothing for him.
        let his = |room: &str, mut row: Row| {
            if !by.whose.is_owner() { return visitor::as_read(&row, room, &by).filter(|row| row.get("text").is_none_or(|text| text != visitor::TAKEN_BACK)); }
            if let Some((who, said)) = fleetd_chat::members::own_words(&row).map(|(who, said)| (who, said.to_owned())) { row.insert("from".into(), who.into()); row.insert("text".into(), said.into()); }
            Some(row)
        };
        hits.extend(own.into_iter().filter(|(_, room, _)| !kept.contains(room)).filter_map(|(at, room, row)| { let row = his(&room, row)?; Some((at, room, row)) }).map(|(at, room, row)| {
            let said = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
            (at, room_words(&room), said("from"), said("text"), href(&room, &said("id"), None))
        }));
        // Joined homes know only the owner. Never search his memory on behalf of another reader.
        let owner = self.shared_for(&by.whose).into_iter().flat_map(|rooms| &rooms.homes).flat_map(|(there, _)| {
            there.projects().into_iter().filter_map(|project| {
                let memory = there.memory(&project, Instant::now() + WAIT)?;
                Some((there.away(&project, "").map(|away| away.host), project, memory))
            })
        });
        let person = self.shared.get().filter(|_| !by.whose.is_owner()).and_then(|rooms| Some((&rooms.shared, self.reader(&by)?)));
        let local = person.iter().flat_map(|(home, reader)| home.home.projects().into_iter().filter_map(|project| {
            let sees = |id: &str| by.open.as_ref().and_then(|rooms| rooms.get(id)).is_some_and(|open| open.kept);
            if !home.home.rooms(&project).iter().any(|id| sees(id)) { return None; }
            let memory = home.memory_for(&project, &reader.me, sees)?;
            Some((None, project, memory))
        }));
        for (host, project, memory) in owner.chain(local) {
            let name = host.as_deref().unwrap_or(&project);
            let Some(home) = memory.home else {
                notes.push(format!("{name} did not answer, so its rooms were not searched."));
                continue;
            };
            if memory.behind { notes.push(format!("{name} did not answer: only what was read of it before was searched.")); }
            else if host.is_some() { notes.push(format!("Of {name} only the newest messages of each room are searched. For older messages, type in:{project}ROOM followed by your words.")); }
            else if memory.truncated { notes.push(format!("Only the newest {} messages of each room were searched.", fleetd_chat::fleets::MEMORY_PAGE)); }
            let p: Project = Arc::new((project.clone(), home));
            rooms.extend(p.1.rooms.iter().map(|room| (room, title(&p, room))).filter(|(_, name)| name.to_lowercase().contains(&needle)).map(|(room, name)| named(&room.id, &name)));
            let mut seen = BTreeSet::new();
            for (e, look) in &memory.rows {
                let Some(room) = p.1.rooms.iter().find(|room| Some(&room.id) == e.room_id.as_ref()) else { continue };
                let Some(said) = changed::words(e, look.as_ref()) else { continue };
                // A message with a thread under it is held twice.
                if !words.matches(&said) || !seen.insert(&e.id) { continue; }
                let at = (e.at / 1000) as i64;
                hits.push((at, title(&p, room), shown(&p, names, &e.actor), said, href(&room.id, &e.id, e.adds.root.as_deref())));
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0));
        results(rooms, hits, notes, first, false)
    }
}

fn results(rooms: Vec<String>, hits: Vec<Hit>, mut notes: Vec<String>, first: &str, scoped: bool) -> (u16, Value) {
    if hits.len() > FOUND { notes.push(format!("The newest {FOUND} finds are shown. More words narrow them.")); }
    let found: String = hits.iter().take(FOUND).map(|(at, room, who, said, href)| {
        let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(*at, 0).map_or_else(String::new, |at| at.format_utc_seconds());
        format!(r#"<a href="{}"><span class="rn">{}<small><time datetime="{at}">{at}</time></small></span><span class="rl">{}: {}</span></a>"#, esc(href), esc(room), esc(who), esc(&around(said, first)))
    }).collect();
    let rooms = rooms.into_iter().take(FOUND).collect::<String>();
    let none = if found.is_empty() && (!scoped || notes.is_empty()) { r#"<p class="stats">No message holds these words.</p>"# } else { "" };
    let notes: String = notes.iter().map(|note| format!(r#"<p class="stats">{}</p>"#, esc(note))).collect();
    (200, json!({"html": format!("{rooms}{none}{found}{notes}")}))
}
