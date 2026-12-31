//! `timer:pass:room-lines`: the lines with which this Fleet calls out to rooms that live elsewhere (fleetd-line), one for each
//! word of `chat.join_rooms`, and one to our own console for each project of `chat.shared_rooms`, so that an agent of ours is
//! called there as any other Fleet's is. It runs when the front serves and when the settings file changes, and at no other time: with
//! both settings empty not one line of fleetd-line runs, but to take back a picture that still stands at a home. The homes of `chat.home_look` get the picture of this Fleet, and the
//! homes of `chat.own_talk_copy` get the owner's own talk beside it.

use crate::residentpasses::Setting;
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_line::{Ground, Headline, Join, Joined, Lines, Looks, MorningRead, MorningSource, OwnTalks, Picture, LOOK_KEY, OWN_TALK_KEY, SELF};
use std::path::Path;
use std::sync::Arc;

const PASS: &str = "timer:pass:room-lines";

struct RoomLines {
    setting: Setting,
    ground: Ground,
    /// Where his page reads the rooms these lines join.
    joined: Arc<Joined>,
    /// What a lead's away headline says, where a line's word names a room for it.
    headline: Headline,
    morning: MorningSource,
    shared: Option<Arc<fleetd_chat::fleets::Shared>>,
    lines: Option<Lines>,
    looks: Looks,
    own_talks: OwnTalks,
}

fn line_words(global: &Path, mut words: Vec<String>, projects: impl IntoIterator<Item = String>) -> Vec<String> {
    for project in projects {
        let own = Join::own(&project);
        let Ok(implicit) = Join::read(&own) else { continue };
        let named: Vec<Join> = words.iter().filter_map(|word| Join::read(word).ok()).collect();
        // The move's setting is written after the state. Until both stand, a frozen or moved project keeps SELF.
        if let Some(new) = named.iter().find(|j| j.project == project && fleetd_line::replaces_self(global, j)) {
            words.retain(|word| !Join::read(word).is_ok_and(|j| j.name == new.name && j.url == SELF));
        } else if !named.iter().any(|j| j.project == project && j.url == SELF) {
            words.retain(|word| !Join::read(word).is_ok_and(|j| j.project == project && j.name == implicit.name));
            words.push(own);
        }
    }
    words
}

impl Body for RoomLines {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        let words = self.setting.value("chat.join_rooms").as_array().into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
        let words = line_words(&self.ground.global, words, self.shared.iter().flat_map(|shared| shared.home.projects()));
        let homes: Vec<String> = self.setting.value(LOOK_KEY).as_array().into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
        let looks_changed = self.looks.set(&words, &homes);
        let talk_homes: Vec<String> = self.setting.value(OWN_TALK_KEY).as_array().into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
        let talks_changed = self.own_talks.set(&words, &talk_homes);
        let side_changed = looks_changed || talks_changed;
        if words.is_empty() {
            // Those that ran end with it.
            return if self.lines.take().is_some() || side_changed { Outcome::Changed } else { Outcome::Unchanged };
        }
        let (ground, joined, headline, morning) = (&self.ground, &self.joined, &self.headline, &self.morning);
        match self.lines.get_or_insert_with(|| Lines::new(ground.clone()).showing(Arc::clone(joined)).saying(Arc::clone(headline)).noting(Arc::clone(morning))).set(&words) {
            Ok(changed) => if changed || side_changed { Outcome::Changed } else { Outcome::Unchanged },
            Err(why) => Outcome::Failed(why),
        }
    }
}

#[cfg(test)]
#[path = "../../../testsupport/home.rs"]
mod fixture;

// danger: lost-data: the front must not stop SELF before both its state and replacement setting are durable.
#[test]
fn room_lines_keep_self_until_its_replacement_stands() {
    use serde_json::json;
    let home = fixture::Home::new("room-lines-self-cut");
    let state = ".state/room-line/self-keeper.json";
    let guest = "guest=https://guest.example".to_owned();
    let old = Join::own("keeper");
    let next = "keeper=https://new.example key=self-keeper callers=".to_owned();
    home.settings(&json!({"chat.shared_rooms": ["general=keeper"]}).to_string());
    let store = fleetd_chat::store::ChatStore::new(home.join("chat"), home.path()).with_settings_root(home.path());
    let shared = fleetd_chat::SharedRooms::open(&store).unwrap();
    let collect = |words| line_words(home.path(), words, shared.projects());
    assert_eq!(collect(vec![guest.clone()]), vec![guest.clone(), old.clone()]);
    assert_eq!(collect(vec![guest.clone(), next.clone()]), vec![guest.clone(), old.clone()]);
    home.write(state, json!({"home": "https://new.example", "came": {"from": "self"}}).to_string());
    assert_eq!(collect(vec![guest.clone()]), vec![guest.clone(), old.clone()]);
    assert_eq!(collect(vec![guest.clone(), old, next.clone()]), vec![guest, next]);
}

pub fn mount(bones: &fleetd_bones::Bones, global: &Path, state_root: &Path, chat: Arc<fleetd_chat::ChatDuty>, chat_dir: &Path, setting: Setting, joined: Arc<Joined>, picture: Picture) -> Result<(), String> {
    let (vault_global, vault_root) = (global.to_path_buf(), state_root.to_path_buf());
    let (shared, own) = (chat.shared(), chat.shared());
    let lines_of = global.to_path_buf();
    let (watched, watched_state) = (global.to_path_buf(), state_root.join("seats"));
    chat.bind_questions(Arc::new(move |room, seat| fleetd_line::open_questions(&lines_of, room, seat)));
    let (said_in, said_chat, said_state) = (global.to_path_buf(), chat_dir.to_path_buf(), state_root.to_path_buf());
    chat.bind_elsewhere(Arc::new(move |afar| {
        let store = fleetd_chat::store::ChatStore::new(&said_chat, &said_state).with_settings_root(&said_in);
        fleetd_line::say(&said_in, &store, afar)
    }));
    let (seats, seats_state) = (global.to_path_buf(), state_root.join("seats"));
    let (said_global, said_root) = (global.to_path_buf(), state_root.to_path_buf());
    let headline: Headline = Arc::new(move |project| {
        let (lead, text, at) = fleetd_console::said::lead_headline(project, &said_global, &said_root)?;
        // A list that does not read lets nothing go.
        let text = match fleetd_gates::land::pushhook::export::ExportLists::load(&said_global, None).holds(&text) {
            Ok(false) => Ok(text),
            Ok(true) => Err("it holds a private name or a key"),
            Err(_) => Err("the private lists do not read"),
        };
        Some((lead, text, at))
    });
    let (note_global, note_root, note_chat) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
    let morning: MorningSource = Arc::new(move |project| {
        let policy = fleetd_seats::team::home_policy(&note_global).ok()?;
        let lead = fleetd_seats::team::lead(&note_global, project, &policy).ok()??;
        let store = fleetd_chat::store::ChatStore::new(&note_chat, &note_root).with_settings_root(&note_global);
        let ans = fleetd_chat::morning_note::read_today(&store, project, &lead, fleetd_infra::time::now_epoch() as i64)?;
        let lists = fleetd_gates::land::pushhook::export::ExportLists::load(&note_global, None);
        let held = match lists.holds(&ans.text) {
            Ok(false) => None,
            Ok(true) => Some("a name of the list"),
            Err(_) => Some("the export list did not read"),
        };
        Some(MorningRead { lead, row_id: ans.row_id, text: ans.text, at: ans.at, held })
    });
    let (kept_global, kept_root) = (global.to_path_buf(), state_root.to_path_buf());
    let joined_global = global.to_path_buf();
    let ground = Ground {
        global: global.to_path_buf(),
        state_root: state_root.to_path_buf(),
        chat_dir: chat_dir.to_path_buf(),
        key: Arc::new(move |name| fleetd_actuators::secrets_cli::read_secret(&vault_global, &vault_root, name).map_err(str::to_owned)),
        own: Arc::new(move |project| Some((crate::startlog::console_url()?.trim_end_matches('/').to_owned(), own.as_ref()?.own_token(project)?))),
        console: Arc::new(|| crate::startlog::owner_url().map(str::to_owned)),
        keep: Arc::new(move |name, key| fleetd_actuators::secrets_cli::keep_project_key(&kept_global, &kept_root, &serde_json::json!({"name": "room-line"}), "room-line", name, Some(key)).map(drop)),
        rejoin: Arc::new(move |join, new, ids| crate::projects::room::rejoin(&joined_global, join, new, ids)),
        ring: Arc::new(move |seat, room, row, asked, new| chat.ring(seat, room, row, asked as f64, new)),
        watch: Arc::new(move |seat| {
            let register = fleetd_seats::record::Register::new(watched_state.clone(), watched.join("seats")).with_global_dir(watched.clone());
            // A record that does not read shows nothing either way.
            let record = register.get_map(seat).ok()?.unwrap_or_default();
            fleetd_seats::working::signs(&watched, Path::new("/proc"), seat, &record, fleetd_infra::time::now_epoch() as f64)
        }),
        refused: Arc::new(move |seat| {
            let register = fleetd_seats::record::Register::new(seats_state.clone(), seats.join("seats")).with_global_dir(seats.clone());
            let end = fleetd_seats::opencodestore::seat_ended(&seats, seat, &register.get_map(seat).ok().flatten()?)?;
            // Only a refusal that its server wrote for the asker: after any other the question stays ours, as before, and one
            // that names its wait is tried again when that is over.
            let (why, began) = (end.for_people?, end.began?);
            if end.retry_at.is_some() {
                return None;
            }
            Some((began as i64, format!("I could not answer: {}", fleetd_seats::pytext::clip(&why, 400))))
        }),
        own_home: crate::startlog::own_home(),
    };
    let looks = Looks::new(ground.clone(), picture);
    let own_talks = OwnTalks::new(ground.clone());
    crate::homering::bind(global, setting.clone(), Arc::clone(&ground.key), ground.own_home.clone());
    bones
        .mount(PASS, Mount {
            inputs: vec![Input::File(global.join("settings.json"))],
            due_in: None,
            at_start: true,
            doc: "the lines this Fleet opens to rooms that live elsewhere (chat.join_rooms), the picture of this Fleet for the homes in chat.home_look, and the owner's own-talk copy for the homes in chat.own_talk_copy; none while they are empty".into(),
            body: Box::new(RoomLines { setting, ground, joined, headline, morning, shared, lines: None, looks, own_talks }),
        })
        .map_err(|e| format!("duty 9 room-lines: {e}"))
}
