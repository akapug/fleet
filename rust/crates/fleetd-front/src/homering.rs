//! The last leg of a card's push (`notify_cli::bind_home_leg`): where no road of this Fleet took it, a home rings the person
//! whose key the line has: the home that this Fleet was started for (`fleetd_line::OwnHome`), or one he
//! pressed Yes to "Show this Fleet" for (`chat.home_look`). The home gets the ids of the cards, those it knows them by where
//! they stand in a room of his there, and nothing of their words.

use crate::residentpasses::Setting;
use fleetd_actuators::notify_cli::{WebLeg, WebMessage};
use fleetd_infra::crypto::sha256_hex;
use fleetd_line::{shown_to, standing_cards, Curl, Join, Key, OwnHome, SELF};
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
        let may = |join: &Join| self.own_home.is(join) || shown_to(&self.global, join, &self.own_home, None, &|key| self.setting.found_strict(key));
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
                Ok(key) if !self.own_home.is(&join) && !shown_to(&self.global, &join, &self.own_home, Some(&key), &|k| self.setting.found_strict(k)) => continue,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: secret: a malformed chat.home_look must not fall back to [] and let HomeRing ring under a combined four grant.
    #[test]
    fn homering_fails_closed_when_home_look_is_malformed() {
        let root = std::env::temp_dir().join(format!("homering-malformed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state/room-line");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("kite-club.json"),
            json!({"home":"https://rooms.example.org","opens":["X","Kites"],"made_by":["Mia","0123456789abcdef"]}).to_string(),
        ).unwrap();
        let settings_path = root.join("settings.json");
        let write_settings = |look: serde_json::Value| {
            std::fs::write(
                &settings_path,
                json!({
                    "chat.join_rooms": ["kite-club=https://rooms.example.org"],
                    "chat.owner_writes_there": ["https://rooms.example.org person=Mia four"],
                    "chat.home_look": look,
                }).to_string(),
            ).unwrap();
        };
        let make_ring = || {
            let duty = Arc::new(fleetd_store::SettingsDuty::new(&root));
            HomeRing {
                global: root.clone(),
                setting: Setting::from_duty(duty),
                key: Arc::new(|_| Err("no key".into())),
                own_home: OwnHome::default(),
                not_there: Mutex::default(),
            }
        };
        write_settings(json!([]));
        assert!(make_ring().ready(), "valid empty home_look inherits four");
        write_settings(json!("unreadable"));
        assert!(!make_ring().ready(), "malformed home_look must fail closed and never inherit four");
        let _ = std::fs::remove_dir_all(&root);
    }
}
