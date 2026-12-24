//! The doors of duty 8's auto-queue (fleetd-tasks resident/autoqueue.rs): the landing engine through duty 4's land service,
//! whose key signs the order, fab's jobs through its client, and the project's checkout through git.

use crate::residentpasses::Setting;
use fleetd_chat::store::ChatStore;
use fleetd_infra::child::capped;
use fleetd_gates::land::next::HandedIn;
use fleetd_gates::land::{git, LandDuty};
use fleetd_tasks::resident::autoqueue::{self, Binds, Door, Place};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const GIT_BOUND: Duration = Duration::from_secs(30);
/// A type check in a cold room takes minutes. One that takes longer than this is read from the engine's log later.
const ANSWER: Duration = Duration::from_secs(600);

pub(crate) fn mount(bones: &fleetd_bones::Bones, global: &Path, land: &Arc<LandDuty>, setting: &Setting, chat: ChatStore) -> Result<(), String> {
    let tell = crate::landtell::bones(&chat.chat_dir, &chat.global_dir);
    let (taking, asked, enters, setting) = (Arc::clone(land), Arc::clone(land), Arc::clone(land), setting.clone());
    let binds = Binds {
        places: Arc::new(move || {
            let on = taking.taking_orders().map_err(|e| e.0)?;
            Ok(on.into_iter().map(|(p, root)| Place { project: p.name, root, trunk: p.trunk }).collect())
        }),
        git: Arc::new(|root, args| {
            let ran = git::run(root, args, GIT_BOUND, &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
            // git config ends with 1 where nothing matches, and merge-tree where the merge conflicts.
            let none = ran.code == 1 && matches!(args.first(), Some(&"config" | &"merge-tree"));
            if ran.ok() || none { Ok(ran.out) } else { Err(format!("git {} in {}: {}", args.join(" "), root.display(), ran.said(160))) }
        }),
        jobs: Arc::new(|root, before| {
            let before = before.map(|rid| rid.to_string());
            let mut words = vec!["job", "list", "--limit", "200"];
            words.extend(before.iter().flat_map(|rid| ["--before", rid.as_str()]));
            let mut ask = std::process::Command::new("fab");
            ask.args(&words).current_dir(root);
            let ran = capped(&mut ask, None, GIT_BOUND, 64 << 20).map_err(|e| format!("fab job list: {e}"))?;
            if !ran.finished() || ran.code() != Some(0) {
                return Err(format!("fab job list did not answer in {}", root.display()));
            }
            let rows = serde_json::from_slice::<Vec<Value>>(&ran.out).map_err(|e| format!("fab job list is no list of jobs: {e}"))?;
            // Past the last row fab says on stderr since when it still has every job (go/cmd/fabclient jobList).
            let note = String::from_utf8_lossy(&ran.err);
            let since = match note.split_once("submitted since ").and_then(|(_, at)| at.split(';').next()) {
                Some(at) => Some(fleetd_infra::time::parse_ts_epoch(at).ok_or_else(|| format!("fab job list has its jobs since {at:?}, which is no time"))?),
                None => None,
            };
            Ok((rows, since))
        }),
        asked: Arc::new(move |project, tips| asked.asked_of(project, tips).map_err(|e| e.0)),
        wrote: Arc::new(move |seat, words| {
            let (rows, notes, _) = fleetd_chat::search::search_answer(&chat, &chat.settings(), words, None, None, Some(seat), Some("7d"), true, true, None);
            match notes.into_iter().find(|n| n.contains("search: stopped at")) {
                Some(why) => Err(why),
                None => Ok(rows),
            }
        }),
        hand_in: Arc::new(move |seat, folder, tip, going| {
            Ok(match enters.enter_for(seat, folder, tip, ANSWER, going).map_err(|e| e.0)? {
                HandedIn::Answered(landed, lines) => Door::Answered(landed, lines.join("; ")),
                HandedIn::Sent(why) => Door::Sent(why),
                HandedIn::Not(why) => Door::Not(why),
            })
        }),
        tell,
        setting: Arc::new(move |key| setting.found_fab(key)),
    };
    autoqueue::mount(bones, global, binds).map_err(|e| format!("duty 8 auto-queue: {e}"))
}

#[cfg(test)]
mod tests {
    use fleetd_bones::clock::Outcome;
    use fleetd_tasks::resident::autoqueue::TICK;
    use serde_json::json;
    use std::sync::Arc;

    /// A project that is on and has no row fails the pass, so a pass that has seats is seen to look.
    #[test]
    fn autoqueue_tick_reads_fab_settings_not_fleet_settings() {
        let root = std::env::temp_dir().join(format!("front-autoqueue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, fab) = (root.join("fleet/_global"), root.join("fab"));
        std::fs::create_dir_all(global.join("land")).unwrap();
        std::fs::create_dir_all(fab.join("_global")).unwrap();
        std::fs::write(global.join("land/shop.json"), "{}").unwrap();
        std::fs::write(global.join("settings.json"), json!({"land.next.on": ["shop"]}).to_string()).unwrap();
        std::fs::write(fab.join("_global/settings.json"), json!({"land.autoqueue_seats": ["*"], "land.autoqueue_look_s": 45}).to_string()).unwrap();
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        let land = Arc::new(fleetd_gates::land::LandDuty::with(fleetd_gates::land::lander::Lander::new(&root.join("fleet"), &fab)));
        let setting = crate::residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::with_homes(&global, Some(&fab))));
        super::mount(&bones, &global, &land, &setting, fleetd_chat::store::ChatStore::new(root.join("chat"), &global)).unwrap();
        // The pass runs beside the clock, so a later look books it.
        let job = crate::testwait::until("no look booked the pass", || {
            let _ = bones.ask(TICK);
            bones.job(TICK).filter(|j| matches!(j.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(why)) if why.contains("shop has no entry")))
        });
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(job.period, Some(std::time::Duration::from_secs(45)));
    }
}
