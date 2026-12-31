//! The last leg of a card's push (`notify_cli::bind_home_leg`): where no road of this Fleet took it, a home rings the person
//! whose key the line has: the home that this Fleet was started for (`fleetd_line::OwnHome`), or one he
//! pressed Yes to "Show this Fleet" for (`chat.home_look`). The home gets the ids of the cards, those it knows them by where
//! they stand in a room of his there, and nothing of their words.

use crate::residentpasses::Setting;
use fleetd_actuators::notify_cli::{WebLeg, WebMessage};
use fleetd_infra::crypto::sha256_hex;
use fleetd_line::{shown_to, standing_cards, Curl, Join, Key, OwnHome, LOOK_KEY, SELF};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A home that knows no such word is left alone this long.
const KNOWS_NOT: Duration = Duration::from_secs(3600);

struct HomeRing {
    global: PathBuf,
    setting: Setting,
    key: Key,
    own_home: OwnHome,
    /// Which homes said so, by their addresses, and when.
    not_there: Mutex<Vec<(String, Instant)>>,
}

impl HomeRing {
    fn homes(&self) -> Vec<Join> {
        // Copied out: no lock is held while the lines' files are read.
        let not_there: Vec<String> = {
            let mut left = self.not_there.lock().unwrap_or_else(PoisonError::into_inner);
            left.retain(|(_, at)| at.elapsed() < KNOWS_NOT);
            left.iter().map(|(url, _)| url.clone()).collect()
        };
        let words = self.setting.value("chat.join_rooms");
        let joins = words.as_array().into_iter().flatten().filter_map(|w| Join::read(w.as_str()?).ok());
        let looks = self.setting.value(LOOK_KEY);
        let looks: Vec<String> = looks.as_array().into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
        let may = |join: &Join| self.own_home.is(join) || shown_to(&self.global, join, &looks);
        joins.filter(|join| join.url != SELF && !not_there.contains(&join.url) && may(join)).collect()
    }
}

impl WebLeg for HomeRing {
    fn ready(&self) -> bool {
        !self.homes().is_empty()
    }

    /// The first home that reached a device of his ends it. The same cards in the same words are the same request, so a home
    /// whose answer was lost does not ring for them again.
    fn send(&self, m: &WebMessage) -> Result<(), String> {
        let ids = m.card.unwrap_or("");
        let request = format!("ring-{}", &sha256_hex(format!("{ids}\n{}", m.body).as_bytes())[..32]);
        let mut said = Vec::new();
        for join in self.homes() {
            let stands = standing_cards(&self.global, &join);
            let cards: Vec<&str> = ids.split(',').map(|id| stands.get(id).map_or(id, |at| &at.card)).collect();
            let rooms: BTreeSet<&str> = ids.split(',').filter_map(|id| Some(stands.get(id)?.room.as_str())).collect();
            let room = rooms.first().copied().filter(|_| rooms.len() == 1);
            let why = match (self.key)(&format!("room-line-{}", join.name)) {
                Err(why) => format!("its key does not read: {why}"),
                Ok(key) => match (Curl { url: join.url.clone(), key }).ring(&request, &cards, room) {
                    (200, Some(1..)) => return Ok(()),
                    (200, _) => "it reached no device of his".into(),
                    (404 | 405, _) => {
                        self.not_there.lock().unwrap_or_else(PoisonError::into_inner).push((join.url, Instant::now()));
                        "it does not ring for a Fleet yet".into()
                    }
                    (0, _) => "no answer".into(),
                    (status, _) => format!("it answered {status}"),
                },
            };
            said.push(format!("{}: {why}", join.name));
        }
        Err(said.join("; "))
    }
}

pub fn bind(global: &Path, setting: Setting, key: Key, own_home: OwnHome) {
    fleetd_actuators::notify_cli::bind_home_leg(global, Arc::new(HomeRing { global: global.to_path_buf(), setting, key, own_home, not_there: Mutex::default() }));
}
