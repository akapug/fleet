//! `timer:pass:room-lines`: the lines with which this Fleet calls out to rooms that live elsewhere (fleetd-line), one for each
//! word of `chat.join_rooms`, and one to our own console for each project of `chat.shared_rooms`, so that an agent of ours is
//! called there as any other Fleet's is. It runs when the front serves and when the settings file changes, and at no other time: with
//! both settings empty not one line of fleetd-line runs.

use crate::residentpasses::Setting;
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_line::{Ground, Join, Joined, Lines, SELF};
use std::path::Path;
use std::sync::Arc;

const PASS: &str = "timer:pass:room-lines";

struct RoomLines {
    setting: Setting,
    ground: Ground,
    /// Where his page reads the rooms these lines join.
    joined: Arc<Joined>,
    shared: Option<Arc<fleetd_chat::fleets::Shared>>,
    lines: Option<Lines>,
}

impl Body for RoomLines {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        let mut words: Vec<String> = self.setting.value("chat.join_rooms").as_array().into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
        for project in self.shared.iter().flat_map(|shared| shared.home.projects()) {
            // One that the owner wrote himself, for another room, stands.
            if !words.iter().any(|w| w.split_whitespace().next() == Some(&format!("{project}={SELF}"))) {
                words.push(Join::own(&project));
            }
        }
        if words.is_empty() {
            // Those that ran end with it.
            return self.lines.take().map_or(Outcome::Unchanged, |_| Outcome::Changed);
        }
        let (ground, joined) = (&self.ground, &self.joined);
        match self.lines.get_or_insert_with(|| Lines::new(ground.clone()).showing(Arc::clone(joined))).set(&words) {
            Ok(true) => Outcome::Changed,
            Ok(false) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

pub fn mount(bones: &fleetd_bones::Bones, global: &Path, state_root: &Path, chat: Arc<fleetd_chat::ChatDuty>, chat_dir: &Path, setting: Setting, joined: Arc<Joined>) -> Result<(), String> {
    let (vault_global, vault_root) = (global.to_path_buf(), state_root.to_path_buf());
    let (shared, own) = (chat.shared(), chat.shared());
    let lines_of = global.to_path_buf();
    let (watched, watched_state) = (global.to_path_buf(), state_root.join("seats"));
    chat.bind_questions(Arc::new(move |room, seat| fleetd_line::open_questions(&lines_of, room, seat)));
    let (seats, seats_state) = (global.to_path_buf(), state_root.join("seats"));
    let ground = Ground {
        global: global.to_path_buf(),
        state_root: state_root.to_path_buf(),
        chat_dir: chat_dir.to_path_buf(),
        key: Arc::new(move |name| fleetd_actuators::secrets_cli::read_secret(&vault_global, &vault_root, name).map_err(str::to_owned)),
        own: Arc::new(move |project| Some((crate::startlog::console_url()?.trim_end_matches('/').to_owned(), own.as_ref()?.own_token(project)?))),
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
    };
    bones
        .mount(PASS, Mount {
            inputs: vec![Input::File(global.join("settings.json"))],
            due_in: None,
            at_start: true,
            doc: "the lines this Fleet opens to rooms that live elsewhere (chat.join_rooms); none while it is empty".into(),
            body: Box::new(RoomLines { setting, ground, joined, shared, lines: None }),
        })
        .map_err(|e| format!("duty 9 room-lines: {e}"))
}
